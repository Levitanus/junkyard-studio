package dev.videorecorder.companion;

import android.Manifest;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.Service;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.pm.ServiceInfo;
import android.graphics.SurfaceTexture;
import android.hardware.camera2.CameraAccessException;
import android.hardware.camera2.CameraCaptureSession;
import android.hardware.camera2.CameraCharacteristics;
import android.hardware.camera2.CameraDevice;
import android.hardware.camera2.CameraManager;
import android.hardware.camera2.CaptureRequest;
import android.hardware.camera2.params.StreamConfigurationMap;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaFormat;
import android.os.Build;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.view.Surface;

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

public final class CameraStreamService extends Service {
    private static final String CHANNEL_ID = "camera_stream";
    private static final int NOTIFICATION_ID = 1;
    private static final int PORT = 27643;
    private static final int WIDTH_LIMIT = 1920;
    private static final int HEIGHT_LIMIT = 1080;
    private static final int FPS = 30;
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
                                session.setRepeatingRequest(request.build(), null, cameraHandler);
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

    private void startServer() throws IOException {
        serverSocket = new ServerSocket(PORT, 1, InetAddress.getByName("127.0.0.1"));
        serverSocket.setSoTimeout(30_000);
        acceptThread =
                new Thread(
                        () -> {
                            while (!stopping) {
                                try {
                                    Socket client = serverSocket.accept();
                                    client.setTcpNoDelay(true);
                                    attachClient(client);
                                    return;
                                } catch (java.net.SocketTimeoutException timeout) {
                                    reportError(getString(R.string.error_no_desktop_client), timeout);
                                    stopSelf();
                                    return;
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
    }

    private void writeHandshake(DataOutputStream stream) throws IOException {
        stream.write(MAGIC);
        stream.writeShort(1);
        stream.writeShort(width);
        stream.writeShort(height);
        stream.writeShort(FPS);
        stream.flush();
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
            }
            if (output != null) {
                writePacket(output, type, flags, ptsNs, payload);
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
