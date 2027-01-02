package com.lht.huaweivr.alvr;

import android.Manifest;
import android.app.Activity;
import android.app.AlertDialog;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.graphics.Color;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.hardware.display.DisplayManager;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.text.Editable;
import android.text.InputFilter;
import android.text.InputType;
import android.text.TextWatcher;
import android.util.Log;
import android.view.Gravity;
import android.view.View;
import android.view.Window;
import android.view.inputmethod.EditorInfo;
import android.widget.Button;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import java.util.Locale;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/** Phone-side 2D launcher with IP + PIN pairing before entering VR. */
public final class HuaweiVrLauncherActivity extends Activity {
    private static final String TAG = "HuaweiVrLauncher";
    private static final int STORAGE_PERMISSION_REQUEST = 8477;
    private static final int PAIRING_PIN_LENGTH = 6;
    private static final long TRUST_POLL_INTERVAL_MS = TrustPollPolicy.DEFAULT_BASE_INTERVAL_MS;

    // Status codes matching Rust JNI in alvr/client_openxr/src/huawei/activity.rs
    private static final int PAIR_STATUS_TRUSTED = 0;
    private static final int PAIR_STATUS_PIN_REQUIRED = 1;
    private static final int PAIR_STATUS_PENDING_TRUST = 2;
    private static final int PAIR_STATUS_INVALID_PIN = 3;
    private static final int PAIR_STATUS_ALREADY_CONNECTED = 4;
    private static final int PAIR_STATUS_INVALID_REQUEST = 5;
    private static final int PAIR_STATUS_INVALID_ADDRESS = -1;
    private static final int PAIR_STATUS_UNREACHABLE = -2;

    private static final int LAUNCH_NONE = 0;
    private static final int LAUNCH_HUAWEI_PROMPT = 1;
    private static final int LAUNCH_DIRECT_VR = 2;

    private static final int COLOR_BACKGROUND = Color.rgb(7, 20, 30);
    private static final int COLOR_CARD = Color.rgb(17, 42, 56);
    private static final int COLOR_INPUT_BG = Color.rgb(11, 29, 41);
    private static final int COLOR_INPUT_STROKE = Color.rgb(52, 102, 120);
    private static final int COLOR_PRIMARY = Color.rgb(44, 178, 199);
    private static final int COLOR_SECONDARY_BTN = Color.rgb(28, 62, 80);
    private static final int COLOR_TEXT = Color.rgb(241, 248, 250);
    private static final int COLOR_SECONDARY = Color.rgb(174, 202, 211);
    private static final int COLOR_SUCCESS = Color.rgb(86, 211, 134);
    private static final int COLOR_WARNING = Color.rgb(246, 196, 83);
    private static final int COLOR_ERROR = Color.rgb(240, 106, 106);

    private final Handler mainHandler = new Handler(Looper.getMainLooper());
    private final ExecutorService networkExecutor = Executors.newSingleThreadExecutor();
    private final TrustPollPolicy trustPollPolicy = TrustPollPolicy.createDefault();

    private boolean nativeLibraryLoaded;
    private boolean activityStarted;
    private boolean activityDestroyed;
    private String clientHostname;
    private String trustedServerIp;
    private String pollingServerIp;
    private int pollingLaunchMode = LAUNCH_NONE;
    private int pollingGeneration;
    private Runnable pendingTrustPollRunnable;
    private String pausedPollingServerIp;
    private int pausedPollingLaunchMode = LAUNCH_NONE;

    private EditText serverIpInput;
    private TextView connectionStatusView;
    private Button pairButton;
    private AlertDialog activePinDialog;

    private native int nativeCheckPairingStatus(String serverAddress, String hostname);

    private native int nativeSubmitPairingPin(
            String serverAddress,
            String hostname,
            String displayName,
            String pairingPin);

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        requestWindowFeature(Window.FEATURE_NO_TITLE);
        getWindow().setStatusBarColor(COLOR_BACKGROUND);
        getWindow().setNavigationBarColor(COLOR_BACKGROUND);

        clientHostname = HuaweiVrActivity.getOrCreateClientHostname(this);
        loadNativeLibraryForPairing();

        setContentView(createContent());
        requestStoragePermissionIfNeeded();
    }

    @Override
    protected void onStart() {
        super.onStart();
        activityStarted = true;
        if (activityDestroyed || pausedPollingServerIp == null) {
            return;
        }
        String resumeIp = pausedPollingServerIp;
        int resumeLaunchMode = pausedPollingLaunchMode;
        clearPausedTrustPolling();

        String currentIp = getCurrentInputServerIp();
        if (trustedServerIp == null && resumeIp.equals(currentIp)) {
            startTrustPolling(resumeIp, resumeLaunchMode);
        }
    }

    @Override
    protected void onStop() {
        activityStarted = false;
        if (!activityDestroyed && !isFinishing() && pollingServerIp != null) {
            pausedPollingServerIp = pollingServerIp;
            pausedPollingLaunchMode = pollingLaunchMode;
        }
        stopTrustPolling();
        super.onStop();
    }

    @Override
    protected void onDestroy() {
        activityDestroyed = true;
        activityStarted = false;
        clearPausedTrustPolling();
        stopTrustPolling();
        dismissActivePinDialog();
        networkExecutor.shutdownNow();
        super.onDestroy();
    }

    private void loadNativeLibraryForPairing() {
        try {
            System.loadLibrary("alvr_client_openxr");
            nativeLibraryLoaded = true;
        } catch (UnsatisfiedLinkError error) {
            nativeLibraryLoaded = false;
            Log.e(TAG, "Failed to load native library for 2D pairing", error);
        }
    }

    private void requestStoragePermissionIfNeeded() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.M
                || (checkSelfPermission(Manifest.permission.READ_EXTERNAL_STORAGE)
                                == PackageManager.PERMISSION_GRANTED
                        && checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE)
                                == PackageManager.PERMISSION_GRANTED)) {
            return;
        }

        requestPermissions(
                new String[] {
                    Manifest.permission.READ_EXTERNAL_STORAGE,
                    Manifest.permission.WRITE_EXTERNAL_STORAGE
                },
                STORAGE_PERMISSION_REQUEST);
    }

    @Override
    public void onRequestPermissionsResult(
            int requestCode, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        if (requestCode == STORAGE_PERMISSION_REQUEST
                && checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE)
                        != PackageManager.PERMISSION_GRANTED) {
            Toast.makeText(this, "未授予存储权限，VR 截图将无法保存。", Toast.LENGTH_LONG).show();
        }
    }

    private View createContent() {
        int horizontalPadding = dp(24);

        LinearLayout content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setPadding(horizontalPadding, dp(28), horizontalPadding, dp(28));
        content.setBackgroundColor(COLOR_BACKGROUND);

        TextView brand = text("ALVR · HUAWEI VR Glass", 14, COLOR_PRIMARY);
        brand.setTypeface(Typeface.DEFAULT, Typeface.BOLD);
        content.addView(brand);

        TextView title = text("开始电脑 VR 串流", 30, COLOR_TEXT);
        title.setTypeface(Typeface.DEFAULT, Typeface.BOLD);
        LinearLayout.LayoutParams titleParams = wrapParams();
        titleParams.topMargin = dp(12);
        content.addView(title, titleParams);

        TextView subtitle = text(
                "先在手机页填写电脑 IP 完成 PIN 配对与电脑信任，信任后以后直连不再需要 PIN 码。",
                16,
                COLOR_SECONDARY);
        subtitle.setLineSpacing(0, 1.25f);
        LinearLayout.LayoutParams subtitleParams = matchWrapParams();
        subtitleParams.topMargin = dp(12);
        content.addView(subtitle, subtitleParams);

        content.addView(createConnectionCard(), cardParams(dp(24)));
        content.addView(createStatusCard(), cardParams(dp(16)));

        Button enterButton = new Button(this);
        enterButton.setAllCaps(false);
        enterButton.setText("连接眼镜并进入 VR");
        enterButton.setTextSize(17);
        enterButton.setTextColor(Color.WHITE);
        enterButton.setTypeface(Typeface.DEFAULT, Typeface.BOLD);
        enterButton.setMinHeight(dp(54));
        enterButton.setBackground(roundedBackground(COLOR_PRIMARY, 16));
        enterButton.setOnClickListener(view -> handleLaunchRequest(LAUNCH_HUAWEI_PROMPT));
        LinearLayout.LayoutParams buttonParams = matchWrapParams();
        buttonParams.topMargin = dp(22);
        content.addView(enterButton, buttonParams);

        Button directButton = new Button(this);
        directButton.setAllCaps(false);
        directButton.setText("眼镜已连接：直接启动");
        directButton.setTextSize(15);
        directButton.setTextColor(COLOR_SECONDARY);
        directButton.setBackgroundColor(Color.TRANSPARENT);
        directButton.setOnClickListener(view -> handleLaunchRequest(LAUNCH_DIRECT_VR));
        LinearLayout.LayoutParams directParams = matchWrapParams();
        directParams.topMargin = dp(6);
        content.addView(directButton, directParams);

        TextView officialNote = text(
                "“连接眼镜并进入 VR”使用 HUAWEI VR SDK 3.5 官方 2D 提示页；插入眼镜后会绕过 VR Launcher，直接进入本应用。",
                13,
                COLOR_SECONDARY);
        officialNote.setLineSpacing(0, 1.2f);
        LinearLayout.LayoutParams noteParams = matchWrapParams();
        noteParams.topMargin = dp(16);
        content.addView(officialNote, noteParams);

        ScrollView scroll = new ScrollView(this);
        scroll.setFillViewport(true);
        scroll.addView(content, new ScrollView.LayoutParams(
                ScrollView.LayoutParams.MATCH_PARENT,
                ScrollView.LayoutParams.WRAP_CONTENT));
        return scroll;
    }

    private View createStatusCard() {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setPadding(dp(20), dp(18), dp(20), dp(18));
        card.setBackground(roundedBackground(COLOR_CARD, 18));

        TextView heading = text("配对与连接流程", 18, COLOR_TEXT);
        heading.setTypeface(Typeface.DEFAULT, Typeface.BOLD);
        card.addView(heading);

        TextView deviceStatus = text(getDeviceStatus(), 14, COLOR_PRIMARY);
        LinearLayout.LayoutParams statusParams = matchWrapParams();
        statusParams.topMargin = dp(10);
        card.addView(deviceStatus, statusParams);

        TextView hostLabel = text("本机标识：" + clientHostname, 12, COLOR_SECONDARY);
        LinearLayout.LayoutParams hostParams = matchWrapParams();
        hostParams.topMargin = dp(4);
        card.addView(hostLabel, hostParams);

        card.addView(step("1", "打开电脑端 ALVR 与 SteamVR，查看显示的电脑局域网 IP"), stepParams());
        card.addView(step("2", "在上方输入电脑 IP 点击“配对 / 检查连接”，首次会弹窗要求输入 6 位 PIN 码"), stepParams());
        card.addView(step("3", "PIN 正确后电脑会弹出“是否信任”，点击信任后以后直连不再需要 PIN 码"), stepParams());
        return card;
    }

    private View createConnectionCard() {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setPadding(dp(20), dp(18), dp(20), dp(18));
        card.setBackground(roundedBackground(COLOR_CARD, 18));

        TextView heading = text("连接电脑（IP 配对）", 18, COLOR_TEXT);
        heading.setTypeface(Typeface.DEFAULT, Typeface.BOLD);
        card.addView(heading);

        String savedIp = loadSavedServerIp();

        connectionStatusView = text(
                savedIp.isEmpty()
                        ? "请先输入电脑局域网 IP 并点击“配对 / 检查连接”"
                        : "目标电脑：" + savedIp + "（点击“配对 / 检查连接”验证状态）",
                14,
                COLOR_PRIMARY);
        connectionStatusView.setLineSpacing(0, 1.2f);
        LinearLayout.LayoutParams statusParams = matchWrapParams();
        statusParams.topMargin = dp(8);
        card.addView(connectionStatusView, statusParams);

        TextView ipLabel = text("电脑局域网 IP", 13, COLOR_SECONDARY);
        LinearLayout.LayoutParams ipLabelParams = matchWrapParams();
        ipLabelParams.topMargin = dp(14);
        card.addView(ipLabel, ipLabelParams);

        serverIpInput = new EditText(this);
        serverIpInput.setSingleLine(true);
        serverIpInput.setInputType(
                InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
        serverIpInput.setImeOptions(EditorInfo.IME_ACTION_DONE);
        serverIpInput.setHint("输入电脑 IP，如 192.168.1.100");
        serverIpInput.setText(savedIp);
        serverIpInput.setTextSize(16);
        serverIpInput.setTextColor(COLOR_TEXT);
        serverIpInput.setHintTextColor(COLOR_SECONDARY);
        serverIpInput.setPadding(dp(14), dp(12), dp(14), dp(12));
        serverIpInput.setBackground(inputBackground());
        serverIpInput.setOnEditorActionListener((v, actionId, event) -> {
            if (actionId == EditorInfo.IME_ACTION_DONE) {
                startPairingCheck(LAUNCH_NONE);
                return true;
            }
            return false;
        });
        serverIpInput.addTextChangedListener(new TextWatcher() {
            @Override
            public void beforeTextChanged(CharSequence s, int start, int count, int after) {
            }

            @Override
            public void onTextChanged(CharSequence s, int start, int before, int count) {
            }

            @Override
            public void afterTextChanged(Editable s) {
                String currentIp = s == null ? "" : s.toString().trim();
                if (pausedPollingServerIp != null && !currentIp.equals(pausedPollingServerIp)) {
                    clearPausedTrustPolling();
                }
                if (pollingServerIp != null && !currentIp.equals(pollingServerIp)) {
                    stopTrustPolling();
                }
            }
        });
        LinearLayout.LayoutParams inputParams = matchWrapParams();
        inputParams.topMargin = dp(6);
        card.addView(serverIpInput, inputParams);

        LinearLayout actionsRow = new LinearLayout(this);
        actionsRow.setOrientation(LinearLayout.HORIZONTAL);
        LinearLayout.LayoutParams rowParams = matchWrapParams();
        rowParams.topMargin = dp(14);

        pairButton = new Button(this);
        pairButton.setAllCaps(false);
        pairButton.setText("配对 / 检查连接");
        pairButton.setTextSize(14);
        pairButton.setTextColor(Color.WHITE);
        pairButton.setTypeface(Typeface.DEFAULT, Typeface.BOLD);
        pairButton.setMinHeight(dp(44));
        pairButton.setBackground(roundedBackground(COLOR_PRIMARY, 12));
        pairButton.setOnClickListener(view -> startPairingCheck(LAUNCH_NONE));
        LinearLayout.LayoutParams saveParams = new LinearLayout.LayoutParams(
                0,
                LinearLayout.LayoutParams.WRAP_CONTENT,
                1.4f);
        saveParams.rightMargin = dp(10);
        actionsRow.addView(pairButton, saveParams);

        Button clearButton = new Button(this);
        clearButton.setAllCaps(false);
        clearButton.setText("清空");
        clearButton.setTextSize(14);
        clearButton.setTextColor(COLOR_TEXT);
        clearButton.setMinHeight(dp(44));
        clearButton.setBackground(roundedBackground(COLOR_SECONDARY_BTN, 12));
        clearButton.setOnClickListener(view -> {
            clearPausedTrustPolling();
            stopTrustPolling();
            trustedServerIp = null;
            serverIpInput.setText("");
            saveServerIp("");
            setStatusMessage("已清空电脑 IP，请重新输入电脑局域网 IP。", COLOR_SECONDARY);
            Toast.makeText(this, "已清空电脑 IP。", Toast.LENGTH_SHORT).show();
        });
        LinearLayout.LayoutParams clearParams = new LinearLayout.LayoutParams(
                0,
                LinearLayout.LayoutParams.WRAP_CONTENT,
                0.7f);
        actionsRow.addView(clearButton, clearParams);

        card.addView(actionsRow, rowParams);

        TextView tip = text(
                "支持 IPv4 / IPv6（可带 :端口，默认 TCP 9943）。首次配对时自动弹出 PIN 码输入框；电脑点击“信任”后以后无需再输 PIN 码。",
                12,
                COLOR_SECONDARY);
        tip.setLineSpacing(0, 1.2f);
        LinearLayout.LayoutParams tipParams = matchWrapParams();
        tipParams.topMargin = dp(10);
        card.addView(tip, tipParams);

        return card;
    }

    private void handleLaunchRequest(int launchMode) {
        String ip = validateAndSaveServerIp();
        if (ip == null) {
            return;
        }

        if (ip.equals(trustedServerIp)) {
            executeLaunch(launchMode);
            return;
        }

        if (!nativeLibraryLoaded) {
            executeLaunch(launchMode);
            return;
        }

        startPairingCheck(launchMode);
    }

    private void startPairingCheck(int launchMode) {
        String ip = validateAndSaveServerIp();
        if (ip == null) {
            return;
        }

        if (!nativeLibraryLoaded) {
            Toast.makeText(this, "Native 配对模块加载失败，请直接进入 VR。", Toast.LENGTH_LONG).show();
            if (launchMode != LAUNCH_NONE) {
                executeLaunch(launchMode);
            }
            return;
        }

        clearPausedTrustPolling();
        stopTrustPolling();
        setPairingBusy(true);
        setStatusMessage("正在连接电脑 " + ip + " 检查信任状态...", COLOR_PRIMARY);

        networkExecutor.execute(() -> {
            int status = nativeCheckPairingStatus(ip, clientHostname);
            mainHandler.post(() -> {
                if (activityDestroyed) {
                    return;
                }
                setPairingBusy(false);
                handlePairingCheckResult(ip, status, launchMode);
            });
        });
    }

    private void handlePairingCheckResult(String ip, int status, int launchMode) {
        switch (status) {
            case PAIR_STATUS_TRUSTED:
                clearPausedTrustPolling();
                trustedServerIp = ip;
                setStatusMessage(
                        "已受电脑信任（" + ip + "），可以直接进入 VR，后续不再需要 PIN 码。",
                        COLOR_SUCCESS);
                if (launchMode != LAUNCH_NONE) {
                    executeLaunch(launchMode);
                } else {
                    Toast.makeText(this, "电脑已信任本设备，可直接进入 VR！", Toast.LENGTH_SHORT).show();
                }
                break;

            case PAIR_STATUS_PIN_REQUIRED:
                clearPausedTrustPolling();
                trustedServerIp = null;
                setStatusMessage(
                        "该电脑尚未信任本手机，请在弹窗中输入电脑端显示的 6 位 PIN 码。",
                        COLOR_WARNING);
                showPinPromptDialog(ip, launchMode);
                break;

            case PAIR_STATUS_PENDING_TRUST:
                trustedServerIp = null;
                setStatusMessage(
                        "PIN 码已验证，请在电脑端 ALVR 弹窗中点击“信任”...",
                        COLOR_WARNING);
                startTrustPolling(ip, launchMode);
                break;

            case PAIR_STATUS_INVALID_ADDRESS:
                setStatusMessage("电脑 IP 格式无效，请检查后重试。", COLOR_ERROR);
                Toast.makeText(this, "电脑 IP 格式无效。", Toast.LENGTH_LONG).show();
                break;

            case PAIR_STATUS_UNREACHABLE:
            default:
                setStatusMessage(
                        "无法连接 " + ip + "，请确认电脑端 ALVR 与 SteamVR 已启动且放行 TCP 9943。",
                        COLOR_ERROR);
                if (launchMode != LAUNCH_NONE) {
                    showUnreachableLaunchDialog(ip, launchMode);
                } else {
                    Toast.makeText(
                            this,
                            "无法连接电脑，请确认 ALVR 和 SteamVR 正在运行。",
                            Toast.LENGTH_LONG).show();
                }
                break;
        }
    }

    private void showPinPromptDialog(String serverIp, int launchMode) {
        dismissActivePinDialog();

        LinearLayout container = new LinearLayout(this);
        container.setOrientation(LinearLayout.VERTICAL);
        container.setPadding(dp(22), dp(14), dp(22), dp(6));

        TextView hint = new TextView(this);
        hint.setText("电脑 " + serverIp + " 尚未信任本手机。\n请输入电脑端 ALVR「设备」页显示的 6 位数字 PIN 码：");
        hint.setTextSize(14);
        hint.setLineSpacing(0, 1.25f);
        container.addView(hint, matchWrapParams());

        EditText pinEdit = new EditText(this);
        pinEdit.setSingleLine(true);
        pinEdit.setInputType(InputType.TYPE_CLASS_NUMBER);
        pinEdit.setFilters(new InputFilter[] { new InputFilter.LengthFilter(PAIRING_PIN_LENGTH) });
        pinEdit.setHint("6 位数字 PIN 码");
        pinEdit.setTextSize(20);
        pinEdit.setTypeface(Typeface.MONOSPACE, Typeface.BOLD);
        pinEdit.setGravity(Gravity.CENTER);
        LinearLayout.LayoutParams editParams = matchWrapParams();
        editParams.topMargin = dp(14);
        container.addView(pinEdit, editParams);

        TextView errorView = new TextView(this);
        errorView.setTextColor(Color.rgb(211, 47, 47));
        errorView.setTextSize(13);
        errorView.setVisibility(View.GONE);
        LinearLayout.LayoutParams errParams = matchWrapParams();
        errParams.topMargin = dp(8);
        container.addView(errorView, errParams);

        AlertDialog dialog = new AlertDialog.Builder(this)
                .setTitle("需要输入配对 PIN 码")
                .setView(container)
                .setCancelable(true)
                .setPositiveButton("提交配对", null)
                .setNegativeButton("取消", (d, which) -> d.dismiss())
                .create();

        dialog.setOnShowListener(d -> {
            Button submitBtn = dialog.getButton(AlertDialog.BUTTON_POSITIVE);
            submitBtn.setOnClickListener(v -> {
                String pin = pinEdit.getText().toString().trim();
                if (!isValidPairingPin(pin)) {
                    errorView.setText("请输入完整的 6 位数字 PIN 码。");
                    errorView.setVisibility(View.VISIBLE);
                    return;
                }

                errorView.setVisibility(View.GONE);
                submitBtn.setEnabled(false);
                submitBtn.setText("验证中...");
                pinEdit.setEnabled(false);

                String deviceName = buildDeviceDisplayName();
                networkExecutor.execute(() -> {
                    int result = nativeSubmitPairingPin(serverIp, clientHostname, deviceName, pin);
                    mainHandler.post(() -> {
                        if (activityDestroyed || !dialog.isShowing()) {
                            return;
                        }
                        submitBtn.setEnabled(true);
                        submitBtn.setText("提交配对");
                        pinEdit.setEnabled(true);

                        switch (result) {
                            case PAIR_STATUS_PENDING_TRUST:
                                dialog.dismiss();
                                setStatusMessage(
                                        "PIN 码正确！电脑端已弹出“是否信任”，请在电脑上点击“信任”...",
                                        COLOR_WARNING);
                                Toast.makeText(
                                        this,
                                        "PIN 码验证成功，请在电脑端点击“信任”！",
                                        Toast.LENGTH_LONG).show();
                                startTrustPolling(serverIp, launchMode);
                                break;

                            case PAIR_STATUS_TRUSTED:
                                dialog.dismiss();
                                clearPausedTrustPolling();
                                stopTrustPolling();
                                trustedServerIp = serverIp;
                                setStatusMessage(
                                        "电脑已信任本设备（" + serverIp + "），后续直连不再需要 PIN 码。",
                                        COLOR_SUCCESS);
                                if (launchMode != LAUNCH_NONE) {
                                    executeLaunch(launchMode);
                                }
                                break;

                            case PAIR_STATUS_INVALID_PIN:
                                errorView.setText("PIN 码错误，请核对电脑端显示的 6 位 PIN 码后重试。");
                                errorView.setVisibility(View.VISIBLE);
                                pinEdit.selectAll();
                                break;

                            default:
                                errorView.setText("连接电脑失败，请确认电脑端 ALVR 与 SteamVR 正在运行。");
                                errorView.setVisibility(View.VISIBLE);
                                break;
                        }
                    });
                });
            });
        });

        activePinDialog = dialog;
        dialog.show();
    }

    private void showUnreachableLaunchDialog(String serverIp, int launchMode) {
        new AlertDialog.Builder(this)
                .setTitle("暂未连接到电脑")
                .setMessage("当前无法连接 " + serverIp
                        + ":9943。\n请确认电脑端已启动 ALVR Dashboard 与 SteamVR。\n\n如果电脑已信任本机，也可以直接进入 VR 等待自动重连。")
                .setPositiveButton("重试检查", (d, which) -> startPairingCheck(launchMode))
                .setNeutralButton("仍然进入 VR", (d, which) -> executeLaunch(launchMode))
                .setNegativeButton("取消", null)
                .show();
    }

    private void startTrustPolling(String serverIp, int launchMode) {
        clearPausedTrustPolling();
        stopTrustPolling();
        if (activityDestroyed || isFinishing()) {
            return;
        }
        if (!activityStarted) {
            pausedPollingServerIp = serverIp;
            pausedPollingLaunchMode = launchMode;
            return;
        }
        pollingServerIp = serverIp;
        pollingLaunchMode = launchMode;
        trustPollPolicy.reset(SystemClock.elapsedRealtime());
        final int generation = ++pollingGeneration;
        scheduleNextTrustPoll(serverIp, generation, TRUST_POLL_INTERVAL_MS);
    }

    private void scheduleNextTrustPoll(final String serverIp, final int generation, long delayMs) {
        if (pendingTrustPollRunnable != null) {
            mainHandler.removeCallbacks(pendingTrustPollRunnable);
            pendingTrustPollRunnable = null;
        }
        final Runnable pollRunnable = new Runnable() {
            @Override
            public void run() {
                if (pendingTrustPollRunnable == this) {
                    pendingTrustPollRunnable = null;
                }
                if (activityDestroyed
                        || !activityStarted
                        || generation != pollingGeneration
                        || !serverIp.equals(pollingServerIp)) {
                    return;
                }
                networkExecutor.execute(() -> {
                    int status = nativeCheckPairingStatus(serverIp, clientHostname);
                    mainHandler.post(() -> {
                        if (activityDestroyed
                                || !activityStarted
                                || generation != pollingGeneration
                                || !serverIp.equals(pollingServerIp)) {
                            return;
                        }
                        switch (status) {
                            case PAIR_STATUS_TRUSTED:
                                int pendingLaunch = pollingLaunchMode;
                                clearPausedTrustPolling();
                                stopTrustPolling();
                                trustedServerIp = serverIp;
                                setStatusMessage(
                                        "配对成功！电脑已信任本设备，之后连接不再需要 PIN 码。",
                                        COLOR_SUCCESS);
                                Toast.makeText(
                                        HuaweiVrLauncherActivity.this,
                                        "配对成功！电脑已信任本设备。",
                                        Toast.LENGTH_LONG).show();
                                if (pendingLaunch != LAUNCH_NONE) {
                                    executeLaunch(pendingLaunch);
                                }
                                break;

                            case PAIR_STATUS_PENDING_TRUST: {
                                TrustPollPolicy.Decision decision =
                                        trustPollPolicy.onPendingTrust(SystemClock.elapsedRealtime());
                                if (decision.action == TrustPollPolicy.ACTION_CONTINUE) {
                                    setStatusMessage(
                                            "PIN 码已验证，等待电脑端弹窗点击“信任”...",
                                            COLOR_WARNING);
                                    scheduleNextTrustPoll(serverIp, generation, decision.nextDelayMs);
                                } else {
                                    clearPausedTrustPolling();
                                    stopTrustPolling();
                                    setStatusMessage(
                                            "等待电脑端确认信任超时，请在电脑端确认后重新点击“配对 / 检查连接”。",
                                            COLOR_WARNING);
                                    Toast.makeText(
                                            HuaweiVrLauncherActivity.this,
                                            "等待电脑确认信任超时，请重试。",
                                            Toast.LENGTH_LONG).show();
                                }
                                break;
                            }

                            case PAIR_STATUS_PIN_REQUIRED:
                                clearPausedTrustPolling();
                                stopTrustPolling();
                                setStatusMessage(
                                        "电脑端拒绝了本次信任请求，如需连接请重新点击“配对 / 检查连接”。",
                                        COLOR_ERROR);
                                Toast.makeText(
                                        HuaweiVrLauncherActivity.this,
                                        "电脑端拒绝了此次信任请求。",
                                        Toast.LENGTH_LONG).show();
                                break;

                            default: {
                                TrustPollPolicy.Decision decision =
                                        trustPollPolicy.onError(SystemClock.elapsedRealtime());
                                if (decision.action == TrustPollPolicy.ACTION_CONTINUE) {
                                    scheduleNextTrustPoll(serverIp, generation, decision.nextDelayMs);
                                } else {
                                    clearPausedTrustPolling();
                                    stopTrustPolling();
                                    if (decision.action == TrustPollPolicy.ACTION_STOP_TIMEOUT) {
                                        setStatusMessage(
                                                "等待电脑端确认信任超时，请在电脑端确认后重新点击“配对 / 检查连接”。",
                                                COLOR_WARNING);
                                        Toast.makeText(
                                                HuaweiVrLauncherActivity.this,
                                                "等待电脑确认信任超时，请重试。",
                                                Toast.LENGTH_LONG).show();
                                    } else {
                                        setStatusMessage(
                                                "多次无法连接 " + serverIp
                                                        + "，已停止轮询，请确认电脑端 ALVR 正在运行后重新点击“配对 / 检查连接”。",
                                                COLOR_ERROR);
                                        Toast.makeText(
                                                HuaweiVrLauncherActivity.this,
                                                "无法连接电脑，已停止自动检查，请重试。",
                                                Toast.LENGTH_LONG).show();
                                    }
                                }
                                break;
                            }
                        }
                    });
                });
            }
        };
        pendingTrustPollRunnable = pollRunnable;
        mainHandler.postDelayed(pollRunnable, delayMs);
    }

    private void stopTrustPolling() {
        pollingGeneration++;
        if (pendingTrustPollRunnable != null) {
            mainHandler.removeCallbacks(pendingTrustPollRunnable);
            pendingTrustPollRunnable = null;
        }
        pollingServerIp = null;
        pollingLaunchMode = LAUNCH_NONE;
    }

    private void clearPausedTrustPolling() {
        pausedPollingServerIp = null;
        pausedPollingLaunchMode = LAUNCH_NONE;
    }

    private String getCurrentInputServerIp() {
        return serverIpInput == null ? "" : serverIpInput.getText().toString().trim();
    }

    private void dismissActivePinDialog() {
        if (activePinDialog != null && activePinDialog.isShowing()) {
            activePinDialog.dismiss();
        }
        activePinDialog = null;
    }

    private void setPairingBusy(boolean busy) {
        if (pairButton != null) {
            pairButton.setEnabled(!busy);
            pairButton.setText(busy ? "连接检查中..." : "配对 / 检查连接");
        }
    }

    private void setStatusMessage(String message, int color) {
        if (connectionStatusView != null) {
            connectionStatusView.setText(message);
            connectionStatusView.setTextColor(color);
        }
    }

    private String validateAndSaveServerIp() {
        String rawIp = serverIpInput == null ? "" : serverIpInput.getText().toString().trim();
        if (rawIp.isEmpty()) {
            Toast.makeText(this, "请先输入电脑局域网 IP。", Toast.LENGTH_LONG).show();
            if (serverIpInput != null) {
                serverIpInput.requestFocus();
            }
            return null;
        }
        if (!isValidServerAddress(rawIp)) {
            Toast.makeText(
                    this,
                    "IP 地址格式无效，请输入如 192.168.1.100 或 192.168.1.100:9943",
                    Toast.LENGTH_LONG).show();
            if (serverIpInput != null) {
                serverIpInput.requestFocus();
            }
            return null;
        }

        if (!rawIp.equals(loadSavedServerIp())) {
            clearPausedTrustPolling();
            trustedServerIp = null;
            saveServerIp(rawIp);
        }
        return rawIp;
    }

    private void executeLaunch(int launchMode) {
        clearPausedTrustPolling();
        stopTrustPolling();
        if (launchMode == LAUNCH_HUAWEI_PROMPT) {
            launchHuaweiPrompt();
        } else if (launchMode == LAUNCH_DIRECT_VR) {
            launchVrActivity();
        }
    }

    private String loadSavedServerIp() {
        SharedPreferences prefs = getSharedPreferences(HuaweiVrActivity.PREFS_NAME, MODE_PRIVATE);
        String saved = prefs.getString(HuaweiVrActivity.PREF_MANUAL_SERVER_IP, "");
        return saved == null ? "" : saved.trim();
    }

    private void saveServerIp(String normalizedIp) {
        getSharedPreferences(HuaweiVrActivity.PREFS_NAME, MODE_PRIVATE)
                .edit()
                .putString(HuaweiVrActivity.PREF_MANUAL_SERVER_IP, normalizedIp)
                .apply();
    }

    private static String buildDeviceDisplayName() {
        String manufacturer = Build.MANUFACTURER == null ? "" : Build.MANUFACTURER.trim();
        String model = Build.MODEL == null ? "" : Build.MODEL.trim();
        if (manufacturer.isEmpty() && model.isEmpty()) {
            return "HUAWEI VR Glass";
        }
        if (model.toLowerCase(Locale.ROOT).startsWith(manufacturer.toLowerCase(Locale.ROOT))) {
            return model + " (VR Glass)";
        }
        return (manufacturer + " " + model).trim() + " (VR Glass)";
    }

    private static boolean isValidPairingPin(String raw) {
        if (raw == null || raw.length() != PAIRING_PIN_LENGTH) {
            return false;
        }
        for (int i = 0; i < raw.length(); i++) {
            char c = raw.charAt(i);
            if (c < '0' || c > '9') {
                return false;
            }
        }
        return true;
    }

    /** Validates IPv4, IPv4:port, IPv6, or [IPv6]:port without DNS blocking. */
    private static boolean isValidServerAddress(String raw) {
        if (raw == null || raw.isEmpty()) {
            return false;
        }

        String host = raw;
        int port = 9943;

        if (raw.startsWith("[")) {
            int closing = raw.indexOf(']');
            if (closing <= 1) {
                return false;
            }
            host = raw.substring(1, closing);
            if (closing + 1 < raw.length()) {
                if (raw.charAt(closing + 1) != ':') {
                    return false;
                }
                port = parsePort(raw.substring(closing + 2));
                if (port <= 0) {
                    return false;
                }
            }
            return isValidIpv6Literal(host);
        }

        int firstColon = raw.indexOf(':');
        int lastColon = raw.lastIndexOf(':');
        if (firstColon > 0 && firstColon == lastColon) {
            // IPv4:port
            host = raw.substring(0, firstColon);
            port = parsePort(raw.substring(firstColon + 1));
            if (port <= 0) {
                return false;
            }
            return isValidIpv4Literal(host);
        }

        if (firstColon >= 0) {
            // Bare IPv6
            return isValidIpv6Literal(raw);
        }

        return isValidIpv4Literal(host);
    }

    private static int parsePort(String portStr) {
        if (portStr == null || portStr.isEmpty() || portStr.length() > 5) {
            return -1;
        }
        int value = 0;
        for (int i = 0; i < portStr.length(); i++) {
            char c = portStr.charAt(i);
            if (c < '0' || c > '9') {
                return -1;
            }
            value = value * 10 + (c - '0');
        }
        return (value >= 1 && value <= 65535) ? value : -1;
    }

    private static boolean isValidIpv4Literal(String host) {
        String[] parts = host.split("\\.", -1);
        if (parts.length != 4) {
            return false;
        }
        boolean allZero = true;
        for (String part : parts) {
            if (part.isEmpty() || part.length() > 3) {
                return false;
            }
            int octet = 0;
            for (int i = 0; i < part.length(); i++) {
                char c = part.charAt(i);
                if (c < '0' || c > '9') {
                    return false;
                }
                octet = octet * 10 + (c - '0');
            }
            if (octet > 255) {
                return false;
            }
            if (octet != 0) {
                allZero = false;
            }
        }
        return !allZero;
    }

    private static boolean isValidIpv6Literal(String host) {
        if (host.isEmpty() || host.equals("::")) {
            return false;
        }
        boolean seenDoubleColon = false;
        int colonCount = 0;
        for (int i = 0; i < host.length(); i++) {
            char c = host.charAt(i);
            boolean isHex = (c >= '0' && c <= '9')
                    || (c >= 'a' && c <= 'f')
                    || (c >= 'A' && c <= 'F');
            if (c == ':') {
                colonCount++;
                if (i + 1 < host.length() && host.charAt(i + 1) == ':') {
                    if (seenDoubleColon) {
                        return false;
                    }
                    seenDoubleColon = true;
                }
            } else if (!isHex && c != '.') {
                return false;
            }
        }
        return colonCount >= 2;
    }

    private String getDeviceStatus() {
        DisplayManager displayManager = (DisplayManager) getSystemService(Context.DISPLAY_SERVICE);
        boolean glassDetected = displayManager != null && displayManager.getDisplays().length > 1;
        return (glassDetected ? "VR Glass：已检测到" : "VR Glass：等待连接")
                + "    手机 IP："
                + getLocalIpAddress();
    }

    @SuppressWarnings("deprecation")
    private String getLocalIpAddress() {
        WifiManager wifiManager = (WifiManager) getApplicationContext()
                .getSystemService(Context.WIFI_SERVICE);
        if (wifiManager == null || wifiManager.getConnectionInfo() == null) {
            return "未连接 WLAN";
        }

        int address = wifiManager.getConnectionInfo().getIpAddress();
        if (address == 0) {
            return "未连接 WLAN";
        }

        return String.format(
                Locale.ROOT,
                "%d.%d.%d.%d",
                address & 0xff,
                address >> 8 & 0xff,
                address >> 16 & 0xff,
                address >> 24 & 0xff);
    }

    private View step(String number, String message) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);

        TextView badge = text(number, 14, Color.WHITE);
        badge.setGravity(Gravity.CENTER);
        badge.setTypeface(Typeface.DEFAULT, Typeface.BOLD);
        badge.setBackground(roundedBackground(COLOR_PRIMARY, 99));
        row.addView(badge, new LinearLayout.LayoutParams(dp(30), dp(30)));

        TextView label = text(message, 15, COLOR_TEXT);
        label.setLineSpacing(0, 1.15f);
        LinearLayout.LayoutParams labelParams = new LinearLayout.LayoutParams(
                0,
                LinearLayout.LayoutParams.WRAP_CONTENT,
                1f);
        labelParams.leftMargin = dp(14);
        row.addView(label, labelParams);
        return row;
    }

    private void launchHuaweiPrompt() {
        Intent prompt = new Intent("com.huawei.android.vr.PROMPT");
        prompt.setPackage(getPackageName());
        if (prompt.resolveActivity(getPackageManager()) != null) {
            startActivity(prompt);
        } else {
            Toast.makeText(this, "官方连接提示不可用，正在直接启动 VR。", Toast.LENGTH_SHORT).show();
            launchVrActivity();
        }
    }

    private void launchVrActivity() {
        Intent intent = new Intent(this, HuaweiVrActivity.class);
        intent.putExtra(HuaweiVrActivity.EXTRA_MANUAL_SERVER_IP, loadSavedServerIp());
        intent.putExtra(HuaweiVrActivity.EXTRA_CLIENT_HOSTNAME, clientHostname);
        startActivity(intent);
    }

    private TextView text(String value, int sizeSp, int color) {
        TextView view = new TextView(this);
        view.setText(value);
        view.setTextSize(sizeSp);
        view.setTextColor(color);
        return view;
    }

    private GradientDrawable roundedBackground(int color, int radiusDp) {
        GradientDrawable drawable = new GradientDrawable();
        drawable.setColor(color);
        drawable.setCornerRadius(dp(radiusDp));
        return drawable;
    }

    private GradientDrawable inputBackground() {
        GradientDrawable drawable = new GradientDrawable();
        drawable.setColor(COLOR_INPUT_BG);
        drawable.setCornerRadius(dp(12));
        drawable.setStroke(dp(1), COLOR_INPUT_STROKE);
        return drawable;
    }

    private LinearLayout.LayoutParams wrapParams() {
        return new LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT,
                LinearLayout.LayoutParams.WRAP_CONTENT);
    }

    private LinearLayout.LayoutParams matchWrapParams() {
        return new LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT);
    }

    private LinearLayout.LayoutParams cardParams(int topMargin) {
        LinearLayout.LayoutParams params = matchWrapParams();
        params.topMargin = topMargin;
        return params;
    }

    private LinearLayout.LayoutParams stepParams() {
        LinearLayout.LayoutParams params = matchWrapParams();
        params.topMargin = dp(16);
        return params;
    }

    private int dp(int value) {
        return Math.round(value * getResources().getDisplayMetrics().density);
    }

    /** Pure backoff, retry-cap, and timeout policy for foreground trust polling. */
    static final class TrustPollPolicy {
        static final long DEFAULT_BASE_INTERVAL_MS = 1000L;
        static final long DEFAULT_MAX_BACKOFF_MS = 16_000L;
        static final int DEFAULT_MAX_CONSECUTIVE_ERRORS = 5;
        static final long DEFAULT_TIMEOUT_MS = 120_000L;

        static final int ACTION_CONTINUE = 0;
        static final int ACTION_STOP_TIMEOUT = 1;
        static final int ACTION_STOP_MAX_ERRORS = 2;

        private final long baseIntervalMs;
        private final long maxBackoffMs;
        private final int maxConsecutiveErrors;
        private final long timeoutMs;

        private long startedAtMs;
        private int consecutiveErrors;

        TrustPollPolicy(
                long baseIntervalMs,
                long maxBackoffMs,
                int maxConsecutiveErrors,
                long timeoutMs) {
            this.baseIntervalMs = baseIntervalMs;
            this.maxBackoffMs = maxBackoffMs;
            this.maxConsecutiveErrors = maxConsecutiveErrors;
            this.timeoutMs = timeoutMs;
        }

        static TrustPollPolicy createDefault() {
            return new TrustPollPolicy(
                    DEFAULT_BASE_INTERVAL_MS,
                    DEFAULT_MAX_BACKOFF_MS,
                    DEFAULT_MAX_CONSECUTIVE_ERRORS,
                    DEFAULT_TIMEOUT_MS);
        }

        void reset(long nowMs) {
            this.startedAtMs = nowMs;
            this.consecutiveErrors = 0;
        }

        int getConsecutiveErrors() {
            return consecutiveErrors;
        }

        Decision onPendingTrust(long nowMs) {
            consecutiveErrors = 0;
            if (isTimedOut(nowMs)) {
                return Decision.stop(ACTION_STOP_TIMEOUT);
            }
            return Decision.retry(baseIntervalMs);
        }

        Decision onError(long nowMs) {
            consecutiveErrors++;
            if (isTimedOut(nowMs)) {
                return Decision.stop(ACTION_STOP_TIMEOUT);
            }
            if (consecutiveErrors >= maxConsecutiveErrors) {
                return Decision.stop(ACTION_STOP_MAX_ERRORS);
            }
            return Decision.retry(computeBackoffDelayMs(consecutiveErrors));
        }

        long computeBackoffDelayMs(int errorCount) {
            if (errorCount <= 0) {
                return baseIntervalMs;
            }
            int shift = Math.min(errorCount, 30);
            long multiplier = 1L << shift;
            if (baseIntervalMs > maxBackoffMs / multiplier) {
                return maxBackoffMs;
            }
            return Math.min(baseIntervalMs * multiplier, maxBackoffMs);
        }

        private boolean isTimedOut(long nowMs) {
            return nowMs - startedAtMs >= timeoutMs;
        }

        static final class Decision {
            final int action;
            final long nextDelayMs;

            private Decision(int action, long nextDelayMs) {
                this.action = action;
                this.nextDelayMs = nextDelayMs;
            }

            static Decision retry(long delayMs) {
                return new Decision(ACTION_CONTINUE, delayMs);
            }

            static Decision stop(int action) {
                return new Decision(action, 0L);
            }
        }
    }
}
