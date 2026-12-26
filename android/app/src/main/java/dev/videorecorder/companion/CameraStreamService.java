package dev.videorecorder.companion;

import android.Manifest;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.Service;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.pm.ServiceInfo;
import android.graphics.Rect;
import android.graphics.SurfaceTexture;
import android.hardware.camera2.CameraAccessException;
import android.hardware.camera2.CameraCaptureSession;
import android.hardware.camera2.CameraCharacteristics;
import android.hardware.camera2.CameraDevice;
import android.hardware.camera2.CameraManager;
import android.hardware.camera2.CaptureRequest;
import android.hardware.camera2.params.RggbChannelVector;
import android.hardware.camera2.params.StreamConfigurationMap;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaFormat;
import android.os.Build;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.util.Range;
import android.util.Rational;
import android.view.Surface;

import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.io.Closeable;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.Collections;
import java.util.Locale;

public final class CameraStreamService extends Service {
    private static final String CHANNEL_ID = "camera_stream";
    private static final int NOTIFICATION_ID = 1;
    private static final int PORT = 27643;
    private static final int WIDTH_LIMIT = 1920;
    private static final int HEIGHT_LIMIT = 1080;
    private static final int FPS = 30;
    private static final int FIRST_CLIENT_TIMEOUT_MS = 60_000;
    private static final byte[] MAGIC = "VRCAM001".getBytes(StandardCharsets.US_ASCII);

    private final Object outputLock = new Object();
    private volatile boolean stopping;
    private volatile DataOutputStream output;
    private byte[] codecConfig;
    private int width;
    private int height;
    private HandlerThread cameraThread;
    private Handler cameraHandler;
    private CameraDevice camera;
    private CameraCaptureSession captureSession;
    private MediaCodec encoder;
    private Surface encoderSurface;
    private ServerSocket serverSocket;
    private volatile Socket clientSocket;
    private Thread acceptThread;
    private Thread drainThread;
    private CaptureRequest.Builder requestBuilder;
    private Rect activeArray;
    private float maxZoom = 1f;
    private float evStep = 1f;
    private String capsPayload = "";
    private int isoValue;
    private long exposureTime;
    private int whiteBalanceTemperature = 6500;
    private int whiteBalanceTint;
    private long sentFrameCount;

    private static final int CONTROL_PACKET_TYPE = 3;
    private static final int CONTROL_REPLY_PACKET_TYPE = 4;
    private static final int MAX_CONTROL_PAYLOAD = 4096;

    @Override
    public void onCreate() {
        super.onCreate();
        createNotificationChannel();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        startInForeground();
        if (cameraThread == null) {
            startStream();
        }
        return START_NOT_STICKY;
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public void onDestroy() {
        stopping = true;
        synchronized (outputLock) {
            output = null;
        }
        closeQuietly(clientSocket);
        closeQuietly(serverSocket);
        joinThread(drainThread);
        joinThread(acceptThread);
        if (camera != null) {
            camera.close();
            camera = null;
        }
        if (captureSession != null) {
            captureSession.close();
            captureSession = null;
        }
        if (encoder != null) {
            try {
                encoder.stop();
            } catch (IllegalStateException ignored) {
            }
            encoder.release();
            encoder = null;
        }
        if (encoderSurface != null) {
            encoderSurface.release();
            encoderSurface = null;
        }
        if (cameraThread != null) {
            cameraThread.quitSafely();
            cameraThread = null;
        }
        stopForeground(STOP_FOREGROUND_REMOVE);
        super.onDestroy();
    }

    private void startInForeground() {
        Notification notification =
                new Notification.Builder(this, CHANNEL_ID)
                        .setContentTitle(getString(R.string.notification_title))
                        .setContentText(getString(R.string.notification_content))
                        .setSmallIcon(R.drawable.ic_camera)
                        .setOngoing(true)
                        .build();
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            startForeground(
                    NOTIFICATION_ID,
                    notification,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA);
        } else {
            startForeground(NOTIFICATION_ID, notification);
        }
    }

    private void createNotificationChannel() {
        NotificationChannel channel =
                new NotificationChannel(
                        CHANNEL_ID,
                        getString(R.string.notification_channel),
                        NotificationManager.IMPORTANCE_LOW);
        getSystemService(NotificationManager.class).createNotificationChannel(channel);
    }

    private void startStream() {
        try {
            cameraThread = new HandlerThread("camera2-capture");
            cameraThread.start();
            cameraHandler = new Handler(cameraThread.getLooper());
            CameraManager manager = getSystemService(CameraManager.class);
            String cameraId = chooseCamera(manager);
            CameraCharacteristics characteristics = manager.getCameraCharacteristics(cameraId);
            StreamConfigurationMap map =
                    characteristics.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP);
            if (map == null) {
                throw new IllegalStateException("Camera returned no output configuration.");
            }
            android.util.Size size = chooseSize(map.getOutputSizes(SurfaceTexture.class));
            width = size.getWidth();
            height = size.getHeight();

            MediaFormat format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height);
            format.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
            format.setInteger(MediaFormat.KEY_BIT_RATE, Math.max(1_500_000, width * height * 4));
            format.setInteger(MediaFormat.KEY_FRAME_RATE, FPS);
            format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1);
            encoder = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC);
            encoder.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
            encoderSurface = encoder.createInputSurface();
            encoder.start();
            startServer();
            startEncoderDrain();

            if (checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
                throw new SecurityException("Camera permission was not granted.");
            }
            manager.openCamera(
                    cameraId,
                    new CameraDevice.StateCallback() {
                        @Override
                        public void onOpened(CameraDevice device) {
                            if (stopping) {
                                device.close();
                                return;
                            }
                            camera = device;
                            createCaptureSession(device);
                        }

                        @Override
                        public void onDisconnected(CameraDevice device) {
                            device.close();
                            camera = null;
                            reportError(getString(R.string.error_camera_disconnected), null);
                        }

                        @Override
                        public void onError(CameraDevice device, int error) {
                            device.close();
                            camera = null;
                            reportError(getString(R.string.error_camera_open, error), null);
                        }
                    },
                    cameraHandler);
        } catch (Exception error) {
            reportError(getString(R.string.error_start_stream, error.getMessage()), error);
        }
    }

    private String chooseCamera(CameraManager manager) throws CameraAccessException {
        String first = null;
        for (String id : manager.getCameraIdList()) {
            if (first == null) {
                first = id;
            }
            Integer facing = manager.getCameraCharacteristics(id).get(CameraCharacteristics.LENS_FACING);
            if (facing != null && facing == CameraCharacteristics.LENS_FACING_BACK) {
                return id;
            }
        }
        if (first == null) {
            throw new IllegalStateException("No camera is available on this phone.");
        }
        return first;
    }

    private android.util.Size chooseSize(android.util.Size[] sizes) {
        if (sizes == null || sizes.length == 0) {
            throw new IllegalStateException("The camera has no compatible output size.");
        }
        return Arrays.stream(sizes)
                .filter(size -> size.getWidth() <= WIDTH_LIMIT && size.getHeight() <= HEIGHT_LIMIT)
                .max((left, right) -> Long.compare(
                        (long) left.getWidth() * left.getHeight(),
                        (long) right.getWidth() * right.getHeight()))
                .orElseGet(() -> Collections.min(
                        Arrays.asList(sizes),
                        (left, right) -> Long.compare(
                                (long) left.getWidth() * left.getHeight(),
                                (long) right.getWidth() * right.getHeight())));
    }

    private void createCaptureSession(CameraDevice device) {
        try {
            device.createCaptureSession(
                    Collections.singletonList(encoderSurface),
                    new CameraCaptureSession.StateCallback() {
                        @Override
                        public void onConfigured(CameraCaptureSession session) {
                            if (stopping) {
                                session.close();
                                return;
                            }
                            captureSession = session;
                            try {
                                CaptureRequest.Builder request =
                                        device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD);
                                request.addTarget(encoderSurface);
                                request.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO);
                                requestBuilder = request;
                                session.setRepeatingRequest(request.build(), null, cameraHandler);
                                sendCapabilities(device);
                            } catch (CameraAccessException error) {
                                reportError(getString(R.string.error_start_capture), error);
                            }
                        }

                        @Override
                        public void onConfigureFailed(CameraCaptureSession session) {
                            session.close();
                            reportError(getString(R.string.error_configure_session), null);
                        }
                    },
                    cameraHandler);
        } catch (CameraAccessException error) {
            reportError(getString(R.string.error_configure_camera), error);
        }
    }

    private void sendCapabilities(CameraDevice device) {
        try {
            CameraCharacteristics characteristics =
                    ((CameraManager) getSystemService(CAMERA_SERVICE))
                            .getCameraCharacteristics(device.getId());
            Rect array = characteristics.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE);
            activeArray = array != null ? new Rect(array) : null;
            Float maxZoomValue = characteristics.get(CameraCharacteristics.SCALER_AVAILABLE_MAX_DIGITAL_ZOOM);
            maxZoom = maxZoomValue != null ? maxZoomValue : 1f;
            Range<Integer> evRange =
                    characteristics.get(CameraCharacteristics.CONTROL_AE_COMPENSATION_RANGE);
            Rational step = characteristics.get(CameraCharacteristics.CONTROL_AE_COMPENSATION_STEP);
            evStep = step != null && step.floatValue() > 0f ? step.floatValue() : 1f;
            int[] wbModes = characteristics.get(CameraCharacteristics.CONTROL_AWB_AVAILABLE_MODES);
            int[] effectModes = characteristics.get(CameraCharacteristics.CONTROL_AVAILABLE_EFFECTS);
            int[] sceneModes = characteristics.get(CameraCharacteristics.CONTROL_AVAILABLE_SCENE_MODES);
            int[] focusModes = characteristics.get(CameraCharacteristics.CONTROL_AF_AVAILABLE_MODES);
            boolean hasFlash = Boolean.TRUE.equals(characteristics.get(CameraCharacteristics.FLASH_INFO_AVAILABLE));
            Range<Integer> isoRange = characteristics.get(CameraCharacteristics.SENSOR_INFO_SENSITIVITY_RANGE);
            Range<Long> exposureRange =
                    characteristics.get(CameraCharacteristics.SENSOR_INFO_EXPOSURE_TIME_RANGE);
            Float minFocus = characteristics.get(CameraCharacteristics.LENS_INFO_MINIMUM_FOCUS_DISTANCE);
            StringBuilder caps = new StringBuilder();
            caps.append("v2\n");
            caps.append("iso ").append(isoRange != null ? isoRange.getLower() : 0)
                    .append(' ').append(isoRange != null ? isoRange.getUpper() : 0).append('\n');
            long minExposureNs = exposureRange != null ? exposureRange.getLower() : 0L;
            long maxExposureNs = exposureRange != null ? exposureRange.getUpper() : 0L;
            caps.append("exposure ").append(minExposureNs).append(' ').append(maxExposureNs).append('\n');
            caps.append("ev ").append(evRange != null ? evRange.getLower() : 0)
                    .append(' ').append(evRange != null ? evRange.getUpper() : 0)
                    .append(' ').append(evStep).append('\n');
            caps.append("focus ").append(minFocus != null ? minFocus : 0f).append('\n');
            caps.append("zoom ").append(maxZoom).append('\n');
            caps.append("wb ").append(wbRange(wbModes)).append('\n');
            caps.append("awb ").append(joinModes(wbModes, WB_MODE_NAMES)).append('\n');
            caps.append("af ").append(joinModes(focusModes, AF_MODE_NAMES)).append('\n');
            caps.append("scene ").append(joinModes(sceneModes, SCENE_MODE_NAMES)).append('\n');
            caps.append("effect ").append(joinModes(effectModes, EFFECT_MODE_NAMES)).append('\n');
            caps.append("flash ").append(hasFlash ? 1 : 0).append('\n');
            caps.append("fps ").append(FPS).append('\n');
            caps.append("size ").append(width).append(' ').append(height).append('\n');
            capsPayload = caps.toString();
            sendControlReply(capsPayload);
        } catch (CameraAccessException error) {
            android.util.Log.w("CameraStreamService", "Could not read camera capabilities", error);
        }
    }

    /**
     * Reports manual white-balance gain limits using only keys available on
     * every Camera2 device: manual gains exist when AWB can be turned off.
     * The RggbChannelVector default is (1, 1, 1, 1) and practical phone gains
     * stay within roughly 1..4 per channel, so that range is advertised.
     */
    private static String wbRange(int[] wbModes) {
        boolean manual = false;
        if (wbModes != null) {
            for (int mode : wbModes) {
                if (mode == CameraCharacteristics.CONTROL_AWB_MODE_OFF) {
                    manual = true;
                    break;
                }
            }
        }
        return manual ? "1 4 4 1" : "none";
    }

    private static String joinModes(int[] modes, java.util.SortedMap<Integer, String> names) {
        StringBuilder text = new StringBuilder();
        if (modes != null) {
            for (int mode : modes) {
                String name = names.get(mode);
                if (name != null) {
                    if (text.length() > 0) {
                        text.append(',');
                    }
                    text.append(name);
                }
            }
        }
        return text.length() > 0 ? text.toString() : "none";
    }

    private static final java.util.SortedMap<Integer, String> WB_MODE_NAMES = buildMap(new Object[][] {
            {CameraCharacteristics.CONTROL_AWB_MODE_OFF, "off"},
            {CameraCharacteristics.CONTROL_AWB_MODE_AUTO, "auto"},
            {CameraCharacteristics.CONTROL_AWB_MODE_INCANDESCENT, "incandescent"},
            {CameraCharacteristics.CONTROL_AWB_MODE_FLUORESCENT, "fluorescent"},
            {CameraCharacteristics.CONTROL_AWB_MODE_WARM_FLUORESCENT, "warm_fluorescent"},
            {CameraCharacteristics.CONTROL_AWB_MODE_DAYLIGHT, "daylight"},
            {CameraCharacteristics.CONTROL_AWB_MODE_CLOUDY_DAYLIGHT, "cloudy"},
            {CameraCharacteristics.CONTROL_AWB_MODE_TWILIGHT, "twilight"},
            {CameraCharacteristics.CONTROL_AWB_MODE_SHADE, "shade"},
    });

    private static final java.util.SortedMap<Integer, String> AF_MODE_NAMES = buildMap(new Object[][] {
            {CameraCharacteristics.CONTROL_AF_MODE_OFF, "off"},
            {CameraCharacteristics.CONTROL_AF_MODE_AUTO, "auto"},
            {CameraCharacteristics.CONTROL_AF_MODE_MACRO, "macro"},
            {CameraCharacteristics.CONTROL_AF_MODE_CONTINUOUS_VIDEO, "continuous"},
            {CameraCharacteristics.CONTROL_AF_MODE_CONTINUOUS_PICTURE, "continuous_picture"},
            {CameraCharacteristics.CONTROL_AF_MODE_EDOF, "edof"},
    });

    private static final java.util.SortedMap<Integer, String> SCENE_MODE_NAMES = buildMap(new Object[][] {
            {CameraCharacteristics.CONTROL_SCENE_MODE_DISABLED, "disabled"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_ACTION, "action"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_NIGHT, "night"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_SUNSET, "sunset"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_PARTY, "party"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_PORTRAIT, "portrait"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_LANDSCAPE, "landscape"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_SPORTS, "sports"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_CANDLELIGHT, "candlelight"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_BARCODE, "barcode"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_FIREWORKS, "fireworks"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_SNOW, "snow"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_BEACH, "beach"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_STEADYPHOTO, "steadyphoto"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_THEATRE, "theatre"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_FACE_PRIORITY, "faces"},
            {CameraCharacteristics.CONTROL_SCENE_MODE_HIGH_SPEED_VIDEO, "high_speed_video"},
    });

    private static final java.util.SortedMap<Integer, String> EFFECT_MODE_NAMES = buildMap(new Object[][] {
            {CameraCharacteristics.CONTROL_EFFECT_MODE_OFF, "off"},
            {CameraCharacteristics.CONTROL_EFFECT_MODE_MONO, "mono"},
            {CameraCharacteristics.CONTROL_EFFECT_MODE_NEGATIVE, "negative"},
            {CameraCharacteristics.CONTROL_EFFECT_MODE_SOLARIZE, "solarize"},
            {CameraCharacteristics.CONTROL_EFFECT_MODE_SEPIA, "sepia"},
            {CameraCharacteristics.CONTROL_EFFECT_MODE_POSTERIZE, "posterize"},
            {CameraCharacteristics.CONTROL_EFFECT_MODE_WHITEBOARD, "whiteboard"},
            {CameraCharacteristics.CONTROL_EFFECT_MODE_BLACKBOARD, "blackboard"},
            {CameraCharacteristics.CONTROL_EFFECT_MODE_AQUA, "aqua"},
    });

    private static java.util.SortedMap<Integer, String> buildMap(Object[][] entries) {
        java.util.SortedMap<Integer, String> map = new java.util.TreeMap<>();
        for (Object[] entry : entries) {
            map.put((Integer) entry[0], (String) entry[1]);
        }
        return map;
    }

    private void sendControlReply(String text) {
        byte[] payload = text.getBytes(StandardCharsets.US_ASCII);
        if (payload.length > MAX_CONTROL_PAYLOAD) {
            payload = Arrays.copyOf(payload, MAX_CONTROL_PAYLOAD);
        }
        try {
            sendPacket(CONTROL_REPLY_PACKET_TYPE, 0, 0, payload);
        } catch (IOException error) {
            if (!stopping) {
                stopSelf();
            }
        }
    }

    private void startServer() throws IOException {
        serverSocket = new ServerSocket(PORT, 1, InetAddress.getByName("127.0.0.1"));
        serverSocket.setSoTimeout(FIRST_CLIENT_TIMEOUT_MS);
        acceptThread =
                new Thread(
                        () -> {
                            boolean hadClient = false;
                            while (!stopping) {
                                try {
                                    Socket client = serverSocket.accept();
                                    client.setTcpNoDelay(true);
                                    attachClient(client);
                                    hadClient = true;
                                    // Wait for the current client to disconnect, then
                                    // accept the next one so desktop reconnects work.
                                    while (!stopping) {
                                        Socket current = clientSocket;
                                        if (current == null || current.isClosed()) {
                                            break;
                                        }
                                        try {
                                            Thread.sleep(200);
                                        } catch (InterruptedException interrupted) {
                                            return;
                                        }
                                    }
                                } catch (java.net.SocketTimeoutException timeout) {
                                    if (!hadClient) {
                                        reportError(getString(R.string.error_no_desktop_client), timeout);
                                        stopSelf();
                                        return;
                                    }
                                    // Keep waiting; a desktop client may reconnect.
                                } catch (IOException error) {
                                    if (!stopping) {
                                        reportError(getString(R.string.error_accept_connection), error);
                                        stopSelf();
                                    }
                                    return;
                                }
                            }
                        },
                        "camera-stream-accept");
        acceptThread.start();
    }

    private void attachClient(Socket client) throws IOException {
        DataOutputStream stream = new DataOutputStream(client.getOutputStream());
        synchronized (outputLock) {
            clientSocket = client;
            writeHandshake(stream);
            if (codecConfig != null) {
                writePacket(stream, 0, 0, 0, codecConfig);
            }
            output = stream;
        }
        try {
            android.os.Bundle parameters = new android.os.Bundle();
            parameters.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0);
            encoder.setParameters(parameters);
        } catch (IllegalStateException error) {
            android.util.Log.d("CameraStreamService", "Could not request a keyframe", error);
        }
        if (!capsPayload.isEmpty()) {
            sendControlReply(capsPayload);
        }
        startControlReader();
    }

    private void writeHandshake(DataOutputStream stream) throws IOException {
        stream.write(MAGIC);
        stream.writeShort(1);
        stream.writeShort(width);
        stream.writeShort(height);
        stream.writeShort(FPS);
        stream.flush();
    }

    private void startControlReader() {
        Thread reader =
                new Thread(
                        () -> {
                            try {
                                DataInputStream input =
                                        new DataInputStream(clientSocket.getInputStream());
                                while (!stopping) {
                                    int length = input.readInt();
                                    if (length < 0 || length > MAX_CONTROL_PAYLOAD) {
                                        return;
                                    }
                                    byte[] payload = new byte[length];
                                    input.readFully(payload);
                                    String command = new String(payload, StandardCharsets.US_ASCII).trim();
                                    if (!command.isEmpty()) {
                                        cameraHandler.post(() -> applyControl(command));
                                    }
                                }
                            } catch (IOException error) {
                                // Desktop closed the socket; release it so the accept
                                // loop can serve the next connection.
                                synchronized (outputLock) {
                                    output = null;
                                }
                                closeQuietly(clientSocket);
                                clientSocket = null;
                            }
                        },
                        "camera-stream-controls");
        reader.setDaemon(true);
        reader.start();
    }

    private void applyControl(String command) {
        CaptureRequest.Builder request = requestBuilder;
        CameraCaptureSession session = captureSession;
        if (request == null || session == null) {
            return;
        }
        int space = command.indexOf(' ');
        String key = space < 0 ? command : command.substring(0, space);
        String value = space < 0 ? "" : command.substring(space + 1).trim();
        try {
            switch (key) {
                case "iso" -> {
                    int iso = Integer.parseInt(value);
                    request.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO);
                    request.set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_OFF);
                    request.set(CaptureRequest.SENSOR_SENSITIVITY, iso);
                    if (exposureTime > 0) {
                        request.set(CaptureRequest.SENSOR_EXPOSURE_TIME, exposureTime);
                    }
                    isoValue = iso;
                }
                case "exposure" -> {
                    long time = Long.parseLong(value);
                    request.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO);
                    request.set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_OFF);
                    request.set(CaptureRequest.SENSOR_EXPOSURE_TIME, time);
                    if (isoValue > 0) {
                        request.set(CaptureRequest.SENSOR_SENSITIVITY, isoValue);
                    }
                    exposureTime = time;
                }
                case "auto_exposure" -> {
                    request.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO);
                    if ("manual".equals(value)) {
                        request.set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_OFF);
                    } else {
                        request.set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_ON);
                        request.set(CaptureRequest.CONTROL_AE_EXPOSURE_COMPENSATION, Integer.parseInt(value));
                    }
                }
                case "focus" -> {
                    float distance = Float.parseFloat(value);
                    request.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO);
                    request.set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_OFF);
                    request.set(CaptureRequest.LENS_FOCUS_DISTANCE, distance);
                }
                case "af" -> {
                    int mode = modeValue(AF_MODE_NAMES, value);
                    request.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO);
                    request.set(CaptureRequest.CONTROL_AF_MODE, mode);
                    request.set(CaptureRequest.LENS_FOCUS_DISTANCE, null);
                }
                case "wb" -> {
                    String[] gains = value.split(" ");
                    if (gains.length == 4) {
                        request.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO);
                        request.set(CaptureRequest.CONTROL_AWB_MODE, CaptureRequest.CONTROL_AWB_MODE_OFF);
                        request.set(CaptureRequest.COLOR_CORRECTION_MODE,
                                CaptureRequest.COLOR_CORRECTION_MODE_TRANSFORM_MATRIX);
                        request.set(CaptureRequest.COLOR_CORRECTION_GAINS, new RggbChannelVector(
                                Float.parseFloat(gains[0]),
                                Float.parseFloat(gains[1]),
                                Float.parseFloat(gains[2]),
                                Float.parseFloat(gains[3])));
                    }
                }
                case "wb_temp" -> {
                    whiteBalanceTemperature = Math.max(2000, Math.min(8000, Integer.parseInt(value)));
                    applyWhiteBalance(request);
                }
                case "wb_tint" -> {
                    whiteBalanceTint = Math.max(-100, Math.min(100, Integer.parseInt(value)));
                    applyWhiteBalance(request);
                }
                case "awb" -> {
                    int mode = modeValue(WB_MODE_NAMES, value);
                    request.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO);
                    request.set(CaptureRequest.COLOR_CORRECTION_MODE,
                            CaptureRequest.COLOR_CORRECTION_MODE_FAST);
                    request.set(CaptureRequest.CONTROL_AWB_MODE, mode);
                }
                case "zoom" -> {
                    float zoom = Float.parseFloat(value);
                    if (activeArray != null && zoom > 1f && maxZoom >= zoom) {
                        float scale = 1f / zoom;
                        int width = activeArray.width();
                        int height = activeArray.height();
                        int cropWidth = Math.round(width * scale);
                        int cropHeight = Math.round(height * scale);
                        int left = activeArray.left + (width - cropWidth) / 2;
                        int top = activeArray.top + (height - cropHeight) / 2;
                        request.set(CaptureRequest.SCALER_CROP_REGION,
                                new Rect(left, top, left + cropWidth, top + cropHeight));
                    } else if (activeArray != null) {
                        request.set(CaptureRequest.SCALER_CROP_REGION, activeArray);
                    }
                }
                case "scene" ->
                        request.set(CaptureRequest.CONTROL_SCENE_MODE, modeValue(SCENE_MODE_NAMES, value));
                case "effect" ->
                        request.set(CaptureRequest.CONTROL_EFFECT_MODE, modeValue(EFFECT_MODE_NAMES, value));
                case "torch" ->
                        request.set(CaptureRequest.FLASH_MODE,
                                "1".equals(value)
                                        ? CaptureRequest.FLASH_MODE_TORCH
                                        : CaptureRequest.FLASH_MODE_OFF);
                case "reset" -> {
                    request.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO);
                    request.set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_ON);
                    request.set(CaptureRequest.CONTROL_AWB_MODE, CaptureRequest.CONTROL_AWB_MODE_AUTO);
                    request.set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO);
                    request.set(CaptureRequest.COLOR_CORRECTION_MODE,
                            CaptureRequest.COLOR_CORRECTION_MODE_FAST);
                        whiteBalanceTemperature = 6500;
                        whiteBalanceTint = 0;
                    request.set(CaptureRequest.CONTROL_AE_EXPOSURE_COMPENSATION, 0);
                    request.set(CaptureRequest.SENSOR_SENSITIVITY, null);
                    request.set(CaptureRequest.SENSOR_EXPOSURE_TIME, null);
                    request.set(CaptureRequest.LENS_FOCUS_DISTANCE, null);
                    request.set(CaptureRequest.SCALER_CROP_REGION, activeArray);
                    request.set(CaptureRequest.FLASH_MODE, CaptureRequest.FLASH_MODE_OFF);
                    request.set(CaptureRequest.CONTROL_SCENE_MODE, CaptureRequest.CONTROL_SCENE_MODE_DISABLED);
                    request.set(CaptureRequest.CONTROL_EFFECT_MODE, CaptureRequest.CONTROL_EFFECT_MODE_OFF);
                    isoValue = 0;
                    exposureTime = 0L;
                }
                default -> {
                    return;
                }
            }
            session.setRepeatingRequest(request.build(), null, cameraHandler);
        } catch (CameraAccessException | IllegalArgumentException | IllegalStateException error) {
            android.util.Log.w("CameraStreamService", "Could not apply camera control: " + command, error);
        }
    }

    private static int modeValue(java.util.SortedMap<Integer, String> names, String value) {
        for (java.util.Map.Entry<Integer, String> entry : names.entrySet()) {
            if (entry.getValue().equals(value)) {
                return entry.getKey();
            }
        }
        return 0;
    }

    private void applyWhiteBalance(CaptureRequest.Builder request) {
        float[] gains = whiteBalanceGains(whiteBalanceTemperature, whiteBalanceTint);
        request.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO);
        request.set(CaptureRequest.CONTROL_AWB_MODE, CaptureRequest.CONTROL_AWB_MODE_OFF);
        request.set(CaptureRequest.COLOR_CORRECTION_MODE,
                CaptureRequest.COLOR_CORRECTION_MODE_TRANSFORM_MATRIX);
        request.set(CaptureRequest.COLOR_CORRECTION_GAINS,
                new RggbChannelVector(gains[0], gains[1], gains[1], gains[2]));
    }

    private static float[] whiteBalanceGains(int temperatureKelvin, int tint) {
        double temperature = temperatureKelvin / 100.0;
        double red;
        double green;
        double blue;
        if (temperature <= 66.0) {
            red = 255.0;
            green = 99.4708025861 * Math.log(temperature) - 161.1195681661;
            blue = temperature <= 19.0
                    ? 0.0
                    : 138.5177312231 * Math.log(temperature - 10.0) - 305.0447927307;
        } else {
            red = 329.698727446 * Math.pow(temperature - 60.0, -0.1332047592);
            green = 288.1221695283 * Math.pow(temperature - 60.0, -0.0755148492);
            blue = 255.0;
        }
        red = Math.max(1.0, Math.min(255.0, red));
        green = Math.max(1.0, Math.min(255.0, green));
        blue = Math.max(1.0, Math.min(255.0, blue));
        double strongest = Math.max(red, Math.max(green, blue));
        float redGain = (float) Math.min(4.0, strongest / red);
        float greenGain = (float) Math.min(4.0, strongest / green);
        float blueGain = (float) Math.min(4.0, strongest / blue);
        double tintScale = Math.pow(2.0, Math.abs(tint) / 100.0);
        if (tint > 0) {
            redGain = (float) Math.min(4.0, redGain * tintScale);
            blueGain = (float) Math.min(4.0, blueGain * tintScale);
        } else if (tint < 0) {
            greenGain = (float) Math.min(4.0, greenGain * tintScale);
        }
        return new float[] {redGain, greenGain, blueGain};
    }

    private void startEncoderDrain() {
        drainThread =
                new Thread(
                        () -> {
                            MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
                            while (!stopping) {
                                int index;
                                try {
                                    index = encoder.dequeueOutputBuffer(info, 10_000);
                                } catch (IllegalStateException error) {
                                    if (!stopping) {
                                        reportError(getString(R.string.error_encoder_stopped), error);
                                    }
                                    return;
                                }
                                if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                                    sendCodecConfiguration(encoder.getOutputFormat());
                                    continue;
                                }
                                if (index == MediaCodec.INFO_TRY_AGAIN_LATER) {
                                    continue;
                                }
                                if (index < 0) {
                                    continue;
                                }
                                try {
                                    ByteBuffer buffer = encoder.getOutputBuffer(index);
                                    if (buffer != null && info.size > 0) {
                                        byte[] data = new byte[info.size];
                                        buffer.position(info.offset);
                                        buffer.limit(info.offset + info.size);
                                        buffer.get(data);
                                        if ((info.flags & MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0) {
                                            sendPacket(0, 0, 0, data);
                                        } else {
                                            int frameFlags =
                                                    (info.flags & MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0 ? 1 : 0;
                                            sendPacket(1, frameFlags, info.presentationTimeUs * 1000L, data);
                                        }
                                    }
                                    if ((info.flags & MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0) {
                                        sendPacket(2, 0, 0, new byte[0]);
                                        stopSelf();
                                        return;
                                    }
                                } catch (IOException error) {
                                    if (!stopping) {
                                        stopSelf();
                                    }
                                    return;
                                } finally {
                                    encoder.releaseOutputBuffer(index, false);
                                }
                            }
                        },
                        "camera-stream-encoder");
        drainThread.start();
    }

    private void sendCodecConfiguration(MediaFormat format) {
        ByteBuffer csd0 = format.getByteBuffer("csd-0");
        ByteBuffer csd1 = format.getByteBuffer("csd-1");
        if (csd0 == null && csd1 == null) {
            return;
        }
        byte[] first = copyBuffer(csd0);
        byte[] second = copyBuffer(csd1);
        if (first.length + second.length == 0) {
            return;
        }
        byte[] config = new byte[first.length + second.length];
        System.arraycopy(first, 0, config, 0, first.length);
        System.arraycopy(second, 0, config, first.length, second.length);
        try {
            sendPacket(0, 0, 0, config);
        } catch (IOException error) {
            if (!stopping) {
                stopSelf();
            }
        }
    }

    private byte[] copyBuffer(ByteBuffer buffer) {
        if (buffer == null) {
            return new byte[0];
        }
        ByteBuffer copy = buffer.duplicate();
        byte[] bytes = new byte[copy.remaining()];
        copy.get(bytes);
        return bytes;
    }

    private void sendPacket(int type, int flags, long ptsNs, byte[] payload) throws IOException {
        synchronized (outputLock) {
            if (type == 0) {
                codecConfig = payload.clone();
                android.util.Log.i(
                        "CameraStreamService",
                        "Cached H.264 codec configuration (" + payload.length + " bytes)");
            }
            if (output != null) {
                writePacket(output, type, flags, ptsNs, payload);
                if (type == 1) {
                    sentFrameCount++;
                    if (sentFrameCount == 1 || sentFrameCount % 300 == 0) {
                        android.util.Log.i(
                                "CameraStreamService",
                                "Sent camera frame " + sentFrameCount + " (" + payload.length + " bytes)");
                    }
                }
            }
        }
    }

    private void writePacket(DataOutputStream stream, int type, int flags, long ptsNs, byte[] payload)
            throws IOException {
        ByteBuffer header = ByteBuffer.allocate(16).order(ByteOrder.BIG_ENDIAN);
        header.put((byte) type);
        header.put((byte) flags);
        header.putShort((short) 0);
        header.putLong(ptsNs);
        header.putInt(payload.length);
        stream.write(header.array());
        stream.write(payload);
        stream.flush();
    }

    private void closeQuietly(Closeable closeable) {
        if (closeable == null) {
            return;
        }
        try {
            closeable.close();
        } catch (IOException error) {
            android.util.Log.d("CameraStreamService", "Could not close camera stream socket", error);
        }
    }

    private void reportError(String message, Throwable error) {
        if (error == null) {
            android.util.Log.e("CameraStreamService", message);
        } else {
            android.util.Log.e("CameraStreamService", message, error);
        }
        Intent broadcast =
                new Intent(MainActivity.ACTION_STREAM_ERROR)
                        .setPackage(getPackageName())
                        .putExtra("error", message);
        sendBroadcast(broadcast);
        stopSelf();
    }

    private void joinThread(Thread thread) {
        if (thread == null || thread == Thread.currentThread()) {
            return;
        }
        thread.interrupt();
        try {
            thread.join(2_000);
            if (thread.isAlive()) {
                android.util.Log.w("CameraStreamService", "Camera stream worker did not stop promptly");
            }
        } catch (InterruptedException error) {
            Thread.currentThread().interrupt();
            android.util.Log.w("CameraStreamService", "Interrupted while stopping camera stream worker", error);
        }
    }
}
