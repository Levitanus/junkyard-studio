package dev.videorecorder.companion;

import android.Manifest;
import android.annotation.SuppressLint;
import android.app.Activity;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.PackageManager;
import android.os.Build;
import android.os.Bundle;
import android.view.Gravity;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.TextView;

public final class MainActivity extends Activity {
    static final String ACTION_STREAM_ERROR = "dev.videorecorder.companion.STREAM_ERROR";
    private static final int REQUEST_PERMISSIONS = 1;

    private TextView status;
    private boolean startAfterPermission;
    private final BroadcastReceiver streamErrorReceiver =
            new BroadcastReceiver() {
                @Override
                public void onReceive(Context context, Intent intent) {
                    String error = intent.getStringExtra("error");
                    if (error != null) {
                        status.setText(getString(R.string.camera_stream_error, error));
                    }
                }
            };

    @Override
    @SuppressLint("UnspecifiedRegisterReceiverFlag")
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        showControls();
        IntentFilter filter = new IntentFilter(ACTION_STREAM_ERROR);
        if (Build.VERSION.SDK_INT >= 33) {
            registerReceiver(streamErrorReceiver, filter, Context.RECEIVER_NOT_EXPORTED);
        } else {
            registerReceiver(streamErrorReceiver, filter);
        }
        handleStartRequest(getIntent());
    }

    @Override
    protected void onDestroy() {
        unregisterReceiver(streamErrorReceiver);
        super.onDestroy();
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        handleStartRequest(intent);
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(requestCode, permissions, results);
        if (requestCode != REQUEST_PERMISSIONS || !startAfterPermission) {
            return;
        }
        startAfterPermission = false;
        if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
            startCameraService();
        } else {
            status.setText(R.string.camera_permission_required);
        }
    }

    private void showControls() {
        LinearLayout layout = new LinearLayout(this);
        layout.setOrientation(LinearLayout.VERTICAL);
        layout.setGravity(Gravity.CENTER);
        int padding = (int) (24 * getResources().getDisplayMetrics().density);
        layout.setPadding(padding, padding, padding, padding);

        TextView title = new TextView(this);
        title.setText(R.string.app_name);
        title.setTextSize(22);
        layout.addView(title);

        status = new TextView(this);
        status.setText(R.string.camera_stream_ready);
        status.setPadding(0, padding / 2, 0, padding / 2);
        layout.addView(status);

        Button start = new Button(this);
        start.setText(R.string.start_camera_stream);
        start.setOnClickListener(view -> requestCameraAndStart());
        layout.addView(start);

        Button stop = new Button(this);
        stop.setText(R.string.stop_camera_stream);
        stop.setOnClickListener(view -> {
            stopService(new Intent(this, CameraStreamService.class));
            status.setText(R.string.camera_stream_stopped);
        });
        layout.addView(stop);
        setContentView(layout);
    }

    private void handleStartRequest(Intent intent) {
        if (intent != null && intent.getBooleanExtra("start_stream", false)) {
            requestCameraAndStart();
        }
    }

    private void requestCameraAndStart() {
        if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
            startCameraService();
            return;
        }
        startAfterPermission = true;
        if (Build.VERSION.SDK_INT >= 33) {
            requestPermissions(
                    new String[] {
                        Manifest.permission.CAMERA,
                        Manifest.permission.POST_NOTIFICATIONS
                    },
                    REQUEST_PERMISSIONS);
        } else {
            requestPermissions(new String[] {Manifest.permission.CAMERA}, REQUEST_PERMISSIONS);
        }
        status.setText(R.string.allow_camera_access);
    }

    private void startCameraService() {
        Intent service = new Intent(this, CameraStreamService.class);
        startForegroundService(service);
        status.setText(R.string.camera_stream_starting);
    }
}
