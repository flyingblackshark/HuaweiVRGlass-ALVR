package com.lht.huaweivr.alvr;

import android.Manifest;
import android.app.Activity;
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
import android.text.InputFilter;
import android.text.InputType;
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

/** Phone-side launcher. VR rendering remains in {@link HuaweiVrActivity}. */
public final class HuaweiVrLauncherActivity extends Activity {
    private static final int STORAGE_PERMISSION_REQUEST = 8477;
    private static final int PAIRING_PIN_LENGTH = 6;
    private static final int COLOR_BACKGROUND = Color.rgb(7, 20, 30);
    private static final int COLOR_CARD = Color.rgb(17, 42, 56);
    private static final int COLOR_INPUT_BG = Color.rgb(11, 29, 41);
    private static final int COLOR_INPUT_STROKE = Color.rgb(52, 102, 120);
    private static final int COLOR_PRIMARY = Color.rgb(44, 178, 199);
    private static final int COLOR_SECONDARY_BTN = Color.rgb(28, 62, 80);
    private static final int COLOR_TEXT = Color.rgb(241, 248, 250);
    private static final int COLOR_SECONDARY = Color.rgb(174, 202, 211);

    private EditText serverIpInput;
    private EditText pairingPinInput;
    private TextView connectionStatusView;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        requestWindowFeature(Window.FEATURE_NO_TITLE);
        getWindow().setStatusBarColor(COLOR_BACKGROUND);
        getWindow().setNavigationBarColor(COLOR_BACKGROUND);
        setContentView(createContent());
        requestStoragePermissionIfNeeded();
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
                "先在电脑端打开 ALVR 和 SteamVR，输入电脑局域网 IP 和 6 位 PIN 码即可直连。",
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
        enterButton.setOnClickListener(view -> {
            if (commitConnectionInputs(true, false)) {
                launchHuaweiPrompt();
            }
        });
        LinearLayout.LayoutParams buttonParams = matchWrapParams();
        buttonParams.topMargin = dp(22);
        content.addView(enterButton, buttonParams);

        Button directButton = new Button(this);
        directButton.setAllCaps(false);
        directButton.setText("眼镜已连接：直接启动");
        directButton.setTextSize(15);
        directButton.setTextColor(COLOR_SECONDARY);
        directButton.setBackgroundColor(Color.TRANSPARENT);
        directButton.setOnClickListener(view -> {
            if (commitConnectionInputs(true, false)) {
                launchVrActivity();
            }
        });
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

        TextView heading = text("连接前检查", 18, COLOR_TEXT);
        heading.setTypeface(Typeface.DEFAULT, Typeface.BOLD);
        card.addView(heading);

        TextView deviceStatus = text(getDeviceStatus(), 14, COLOR_PRIMARY);
        LinearLayout.LayoutParams statusParams = matchWrapParams();
        statusParams.topMargin = dp(10);
        card.addView(deviceStatus, statusParams);

        card.addView(step("1", "电脑与手机连接同一局域网"), stepParams());
        card.addView(step("2", "打开电脑端 ALVR 与 SteamVR，查看「设备」页显示的 IP 和 6 位 PIN 码"), stepParams());
        card.addView(step("3", "输入上方 IP 和 PIN 码后连接 VR Glass，验证通过即自动开始串流"), stepParams());
        return card;
    }

    private View createConnectionCard() {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setPadding(dp(20), dp(18), dp(20), dp(18));
        card.setBackground(roundedBackground(COLOR_CARD, 18));

        TextView heading = text("连接电脑（IP + PIN 码）", 18, COLOR_TEXT);
        heading.setTypeface(Typeface.DEFAULT, Typeface.BOLD);
        card.addView(heading);

        String savedIp = loadSavedServerIp();
        String savedPin = loadSavedPairingPin();

        connectionStatusView = text(formatConnectionStatus(savedIp, savedPin), 14, COLOR_PRIMARY);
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
        serverIpInput.setImeOptions(EditorInfo.IME_ACTION_NEXT);
        serverIpInput.setHint("输入电脑 IP，如 192.168.1.100");
        serverIpInput.setText(savedIp);
        serverIpInput.setTextSize(15);
        serverIpInput.setTextColor(COLOR_TEXT);
        serverIpInput.setHintTextColor(COLOR_SECONDARY);
        serverIpInput.setPadding(dp(14), dp(12), dp(14), dp(12));
        serverIpInput.setBackground(inputBackground());
        LinearLayout.LayoutParams inputParams = matchWrapParams();
        inputParams.topMargin = dp(6);
        card.addView(serverIpInput, inputParams);

        TextView pinLabel = text("配对 PIN 码（6 位数字）", 13, COLOR_SECONDARY);
        LinearLayout.LayoutParams pinLabelParams = matchWrapParams();
        pinLabelParams.topMargin = dp(12);
        card.addView(pinLabel, pinLabelParams);

        pairingPinInput = new EditText(this);
        pairingPinInput.setSingleLine(true);
        pairingPinInput.setInputType(InputType.TYPE_CLASS_NUMBER);
        pairingPinInput.setFilters(new InputFilter[] { new InputFilter.LengthFilter(PAIRING_PIN_LENGTH) });
        pairingPinInput.setImeOptions(EditorInfo.IME_ACTION_DONE);
        pairingPinInput.setHint("输入电脑端显示的 6 位 PIN 码");
        pairingPinInput.setText(savedPin);
        pairingPinInput.setTextSize(17);
        pairingPinInput.setTypeface(Typeface.MONOSPACE, Typeface.BOLD);
        pairingPinInput.setTextColor(COLOR_TEXT);
        pairingPinInput.setHintTextColor(COLOR_SECONDARY);
        pairingPinInput.setPadding(dp(14), dp(12), dp(14), dp(12));
        pairingPinInput.setBackground(inputBackground());
        pairingPinInput.setOnEditorActionListener((v, actionId, event) -> {
            if (actionId == EditorInfo.IME_ACTION_DONE) {
                commitConnectionInputs(false, true);
                return true;
            }
            return false;
        });
        LinearLayout.LayoutParams pinInputParams = matchWrapParams();
        pinInputParams.topMargin = dp(6);
        card.addView(pairingPinInput, pinInputParams);

        LinearLayout actionsRow = new LinearLayout(this);
        actionsRow.setOrientation(LinearLayout.HORIZONTAL);
        LinearLayout.LayoutParams rowParams = matchWrapParams();
        rowParams.topMargin = dp(14);

        Button saveButton = new Button(this);
        saveButton.setAllCaps(false);
        saveButton.setText("保存配置");
        saveButton.setTextSize(14);
        saveButton.setTextColor(Color.WHITE);
        saveButton.setTypeface(Typeface.DEFAULT, Typeface.BOLD);
        saveButton.setMinHeight(dp(42));
        saveButton.setBackground(roundedBackground(COLOR_PRIMARY, 12));
        saveButton.setOnClickListener(view -> commitConnectionInputs(false, true));
        LinearLayout.LayoutParams saveParams = new LinearLayout.LayoutParams(
                0,
                LinearLayout.LayoutParams.WRAP_CONTENT,
                1f);
        saveParams.rightMargin = dp(10);
        actionsRow.addView(saveButton, saveParams);

        Button clearButton = new Button(this);
        clearButton.setAllCaps(false);
        clearButton.setText("清空");
        clearButton.setTextSize(14);
        clearButton.setTextColor(COLOR_TEXT);
        clearButton.setMinHeight(dp(42));
        clearButton.setBackground(roundedBackground(COLOR_SECONDARY_BTN, 12));
        clearButton.setOnClickListener(view -> {
            serverIpInput.setText("");
            pairingPinInput.setText("");
            saveConnectionConfig("", "");
            connectionStatusView.setText(formatConnectionStatus("", ""));
            Toast.makeText(this, "已清空电脑 IP 和 PIN 码。", Toast.LENGTH_SHORT).show();
        });
        LinearLayout.LayoutParams clearParams = new LinearLayout.LayoutParams(
                0,
                LinearLayout.LayoutParams.WRAP_CONTENT,
                1f);
        actionsRow.addView(clearButton, clearParams);

        card.addView(actionsRow, rowParams);

        TextView tip = text(
                "支持 IPv4 / IPv6（可带 :端口，默认 TCP 9943）。PIN 码验证通过后电脑会自动信任本设备，无需再手动点击信任。",
                12,
                COLOR_SECONDARY);
        tip.setLineSpacing(0, 1.2f);
        LinearLayout.LayoutParams tipParams = matchWrapParams();
        tipParams.topMargin = dp(10);
        card.addView(tip, tipParams);

        return card;
    }

    private String loadSavedServerIp() {
        SharedPreferences prefs = getSharedPreferences(HuaweiVrActivity.PREFS_NAME, MODE_PRIVATE);
        String saved = prefs.getString(HuaweiVrActivity.PREF_MANUAL_SERVER_IP, "");
        return saved == null ? "" : saved.trim();
    }

    private String loadSavedPairingPin() {
        SharedPreferences prefs = getSharedPreferences(HuaweiVrActivity.PREFS_NAME, MODE_PRIVATE);
        String saved = prefs.getString(HuaweiVrActivity.PREF_PAIRING_PIN, "");
        return saved == null ? "" : saved.trim();
    }

    private void saveConnectionConfig(String normalizedIp, String normalizedPin) {
        getSharedPreferences(HuaweiVrActivity.PREFS_NAME, MODE_PRIVATE)
                .edit()
                .putString(HuaweiVrActivity.PREF_MANUAL_SERVER_IP, normalizedIp)
                .putString(HuaweiVrActivity.PREF_PAIRING_PIN, normalizedPin)
                .apply();
    }

    private String formatConnectionStatus(String ip, String pin) {
        if (ip == null || ip.isEmpty() || pin == null || pin.isEmpty()) {
            return "未完成配置：请填写电脑 IP 与 6 位 PIN 码";
        }
        return "已配置直连：" + ip + "  ·  PIN " + pin;
    }

    private boolean commitConnectionInputs(boolean requireComplete, boolean showSuccessToast) {
        String rawIp = serverIpInput == null ? "" : serverIpInput.getText().toString().trim();
        String rawPin = pairingPinInput == null ? "" : pairingPinInput.getText().toString().trim();

        if (requireComplete && rawIp.isEmpty()) {
            Toast.makeText(this, "请先输入电脑局域网 IP。", Toast.LENGTH_LONG).show();
            if (serverIpInput != null) {
                serverIpInput.requestFocus();
            }
            return false;
        }
        if (!rawIp.isEmpty() && !isValidServerAddress(rawIp)) {
            Toast.makeText(
                    this,
                    "IP 地址格式无效，请输入如 192.168.1.100 或 192.168.1.100:9943",
                    Toast.LENGTH_LONG).show();
            if (serverIpInput != null) {
                serverIpInput.requestFocus();
            }
            return false;
        }

        if (requireComplete && rawPin.isEmpty()) {
            Toast.makeText(this, "请输入电脑端 ALVR 显示的 6 位数字 PIN 码。", Toast.LENGTH_LONG).show();
            if (pairingPinInput != null) {
                pairingPinInput.requestFocus();
            }
            return false;
        }
        if (!rawPin.isEmpty() && !isValidPairingPin(rawPin)) {
            Toast.makeText(this, "PIN 码必须为 6 位数字。", Toast.LENGTH_LONG).show();
            if (pairingPinInput != null) {
                pairingPinInput.requestFocus();
            }
            return false;
        }

        saveConnectionConfig(rawIp, rawPin);
        if (connectionStatusView != null) {
            connectionStatusView.setText(formatConnectionStatus(rawIp, rawPin));
        }
        if (showSuccessToast) {
            String msg = (!rawIp.isEmpty() && !rawPin.isEmpty())
                    ? "已保存：" + rawIp + "（PIN " + rawPin + "）"
                    : "已保存配置（启动前需同时填写 IP 和 6 位 PIN 码）。";
            Toast.makeText(this, msg, Toast.LENGTH_SHORT).show();
        }
        return true;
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

    /** Validates empty (auto), IPv4, IPv4:port, IPv6, or [IPv6]:port without DNS blocking. */
    private static boolean isValidServerAddress(String raw) {
        if (raw == null || raw.isEmpty()) {
            return true;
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
        intent.putExtra(HuaweiVrActivity.EXTRA_PAIRING_PIN, loadSavedPairingPin());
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
}
