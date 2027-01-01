package com.lht.huaweivr.alvr;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.ActivityInfo;
import android.os.Bundle;
import android.os.PowerManager;
import android.util.Log;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.Window;
import android.view.WindowManager;

import com.huawei.hvr.LibUpdateClient;

import java.security.SecureRandom;
import java.util.Locale;

/** Huawei VR Glass entry point matching the lifecycle used by the official HVRSDK demo. */
public final class HuaweiVrActivity extends Activity implements SurfaceHolder.Callback {
    private static final String TAG = "HuaweiVrActivity";
    private static final long NATIVE_STOP_TIMEOUT_MS = 1500L;
    public static final String PREFS_NAME = "alvr_huawei_prefs";
    public static final String PREF_MANUAL_SERVER_IP = "manual_server_ip";
    public static final String EXTRA_MANUAL_SERVER_IP = "manual_server_ip";
    public static final String PREF_CLIENT_HOSTNAME = "client_hostname";
    public static final String EXTRA_CLIENT_HOSTNAME = "client_hostname";

    private final Object nativeLifecycleLock = new Object();
    private boolean nativeLibraryLoaded;
    private boolean nativeStarted;
    private boolean nativeStopping;

    private native boolean nativeSetManualServerIp(String serverAddress);
    private native boolean nativeSetClientHostname(String hostname);
    private native boolean nativeStart(Surface surface);
    private native void nativeRequestStop();
    private native boolean nativeStop(long timeoutMs);

    public static String getOrCreateClientHostname(Context context) {
        SharedPreferences prefs = context.getSharedPreferences(PREFS_NAME, MODE_PRIVATE);
        String saved = prefs.getString(PREF_CLIENT_HOSTNAME, "");
        if (saved != null && !saved.trim().isEmpty()) {
            return saved.trim();
        }

        SecureRandom random = new SecureRandom();
        String generated = String.format(
                Locale.ROOT,
                "%04d.client.local.",
                random.nextInt(10000));
        prefs.edit().putString(PREF_CLIENT_HOSTNAME, generated).apply();
        return generated;
    }

    private String resolveManualServerIp() {
        Intent intent = getIntent();
        if (intent != null && intent.hasExtra(EXTRA_MANUAL_SERVER_IP)) {
            String extra = intent.getStringExtra(EXTRA_MANUAL_SERVER_IP);
            if (extra != null) {
                return extra.trim();
            }
        }

        SharedPreferences prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE);
        String saved = prefs.getString(PREF_MANUAL_SERVER_IP, "");
        return saved == null ? "" : saved.trim();
    }

    private String resolveClientHostname() {
        Intent intent = getIntent();
        if (intent != null && intent.hasExtra(EXTRA_CLIENT_HOSTNAME)) {
            String extra = intent.getStringExtra(EXTRA_CLIENT_HOSTNAME);
            if (extra != null && !extra.trim().isEmpty()) {
                return extra.trim();
            }
        }

        return getOrCreateClientHostname(this);
    }

    private void stopNativeIfNeeded() {
        synchronized (nativeLifecycleLock) {
            if (!nativeLibraryLoaded || !nativeStarted || nativeStopping) {
                return;
            }
            nativeStopping = true;
            nativeStarted = false;
        }

        Log.i(TAG, "Requesting ALVR native runtime shutdown");
        nativeRequestStop();

        Thread shutdownThread = new Thread(new Runnable() {
            @Override
            public void run() {
                boolean stoppedCleanly = false;
                try {
                    stoppedCleanly = nativeStop(NATIVE_STOP_TIMEOUT_MS);
                } catch (Throwable error) {
                    Log.e(TAG, "ALVR native shutdown threw an exception", error);
                }

                if (stoppedCleanly) {
                    Log.i(TAG, "ALVR native runtime stopped cleanly");
                    synchronized (nativeLifecycleLock) {
                        nativeStopping = false;
                    }
                } else {
                    Log.e(
                            TAG,
                            "ALVR native runtime did not stop within "
                                    + NATIVE_STOP_TIMEOUT_MS
                                    + " ms; terminating process as fallback");
                    android.os.Process.killProcess(android.os.Process.myPid());
                }
            }
        }, "alvr-huawei-stop");
        shutdownThread.start();
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);

        requestWindowFeature(Window.FEATURE_NO_TITLE);
        getWindow().setFlags(
                WindowManager.LayoutParams.FLAG_FULLSCREEN,
                WindowManager.LayoutParams.FLAG_FULLSCREEN);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        setRequestedOrientation(ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE);

        PowerManager powerManager = (PowerManager) getSystemService(POWER_SERVICE);
        if (powerManager != null && powerManager.isSustainedPerformanceModeSupported()) {
            try {
                getWindow().setSustainedPerformanceMode(true);
                Log.i(TAG, "Enabled Android sustained performance mode");
            } catch (RuntimeException e) {
                Log.w(TAG, "Failed to enable Android sustained performance mode", e);
            }
        } else {
            Log.i(TAG, "Android sustained performance mode not supported on this device");
        }

        Log.i(TAG, "Initializing Huawei VR SDK Service bridge");
        boolean bridgeInitialized = false;
        try {
            bridgeInitialized = new LibUpdateClient(this).runUpdate();
        } catch (Throwable error) {
            Log.e(TAG, "Huawei VR SDK Service bridge initialization threw an exception", error);
        }
        if (!bridgeInitialized) {
            Log.e(TAG, "Huawei VR SDK Service bridge initialization failed; aborting VR launch");
            finish();
            return;
        }

        try {
            System.loadLibrary("xr_loader");
        } catch (UnsatisfiedLinkError error) {
            Log.w(TAG, "Optional preload of libxr_loader.so failed; native loader will retry", error);
        }

        try {
            System.loadLibrary("alvr_client_openxr");
        } catch (UnsatisfiedLinkError error) {
            Log.e(TAG, "Failed to load ALVR native library", error);
            finish();
            return;
        }
        synchronized (nativeLifecycleLock) {
            nativeLibraryLoaded = true;
        }
        Log.i(TAG, "Huawei bridge and ALVR native library initialized");

        SurfaceView view = new SurfaceView(this);
        setContentView(view);
        view.getHolder().addCallback(this);
    }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {
        Log.i(TAG, "Surface created");
    }

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
        Log.i(TAG, "Surface changed: " + width + "x" + height + ", format=" + format);
        synchronized (nativeLifecycleLock) {
            if (!nativeLibraryLoaded || nativeStarted || nativeStopping) {
                return;
            }
            nativeStarted = true;
        }

        String manualServerIp = resolveManualServerIp();
        if (!manualServerIp.isEmpty()) {
            Log.i(TAG, "Applying ALVR server IP: " + manualServerIp);
        } else {
            Log.w(TAG, "No ALVR server IP configured; direct connection will wait");
        }
        try {
            if (!nativeSetManualServerIp(manualServerIp)) {
                Log.w(TAG, "Manual server IP rejected by native layer: " + manualServerIp);
            }
        } catch (Throwable error) {
            Log.w(TAG, "Failed to pass manual server IP to native layer", error);
        }

        String clientHostname = resolveClientHostname();
        Log.i(TAG, "Applying ALVR client hostname: " + clientHostname);
        try {
            if (!nativeSetClientHostname(clientHostname)) {
                Log.w(TAG, "Client hostname rejected by native layer: " + clientHostname);
            }
        } catch (Throwable error) {
            Log.w(TAG, "Failed to pass client hostname to native layer", error);
        }

        if (!nativeStart(holder.getSurface())) {
            synchronized (nativeLifecycleLock) {
                nativeStarted = false;
            }
            Log.e(TAG, "Failed to start ALVR native runtime");
        }
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {
        Log.i(TAG, "Surface destroyed; stopping ALVR native runtime");
        stopNativeIfNeeded();
    }

    @Override
    protected void onStop() {
        Log.i(TAG, "Activity stopped; shutting down ALVR before returning to Glass Home");
        stopNativeIfNeeded();
        super.onStop();
        if (!isFinishing()) {
            finishAndRemoveTask();
        }
    }

    @Override
    protected void onDestroy() {
        stopNativeIfNeeded();
        super.onDestroy();
    }
}
