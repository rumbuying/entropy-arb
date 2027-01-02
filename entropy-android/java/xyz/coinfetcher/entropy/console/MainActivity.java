package xyz.coinfetcher.entropy.console;

import android.app.Activity;
import android.app.AlertDialog;
import android.app.DownloadManager;
import android.content.Context;
import android.content.DialogInterface;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.res.Configuration;
import android.graphics.Bitmap;
import android.graphics.Color;
import android.graphics.drawable.GradientDrawable;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.text.InputType;
import android.util.Base64;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewGroup;
import android.webkit.CookieManager;
import android.webkit.DownloadListener;
import android.webkit.HttpAuthHandler;
import android.webkit.JsResult;
import android.webkit.SslErrorHandler;
import android.webkit.URLUtil;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceError;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.webkit.WebViewDatabase;
import android.widget.Button;
import android.widget.CheckBox;
import android.widget.CompoundButton;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.ProgressBar;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.security.KeyStore;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;

import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/**
 * Native Android shell for the Entropy live-trading web consoles.
 *
 * Pages (all served by the existing nginx Basic-Auth protected host):
 *   /                      总控门户
 *   /arb/                  套利控制台
 *   /grid/                 网格控制台
 *   /ledger/               量化总账本
 *   /arb/                  套利控制台
 *   /grid/                 网格控制台
 *   /mev/                  多链闪电清算控制台
 *   /mm/                   纯 Maker 做市控制台
 *   /cta/                  动量杠铃控制台
 *   /ledger/notifications  Telegram 通知设置
 *
 * No third-party libraries: pure Android SDK so the APK can be built with
 * aapt2 + javac + d8 + apksigner only (see build.sh).
 */
public class MainActivity extends Activity {

    private static final String PREF = "entropy_console";
    private static final String DEFAULT_BASE = "https://taoli.coinfetcher.xyz";
    private static final String KEY_BASE = "base_url";
    private static final String KEY_USER = "auth_user";
    private static final String KEY_PASS_LEGACY = "auth_pass";
    private static final String KEY_PASS_ENC = "auth_pass_enc";
    private static final String KEY_AUTO = "auto_refresh";
    private static final String KEY_TAB = "last_tab";
    private static final String KEYSTORE_ALIAS = "entropy_console_auth_key_v1";

    private static final String[][] TABS = {
            {"门户", "/"},
            {"总账本", "/ledger/"},
            {"套利", "/arb/"},
            {"网格", "/grid/"},
            {"清算", "/mev/"},
            {"做市", "/mm/"},
            {"动量", "/cta/"},
            {"通知", "/ledger/notifications"},
    };

    private static final int NAVY = 0xff0f172a;
    private static final int DARK_DIVIDER = 0xff1e293b;
    private static final int DARK_TEXT_DIM = 0xff94a3b8;
    private static final int TEAL = 0xff0d9488;
    private static final int TEXT_DIM = 0xff526071;
    private static final int PAGE_BG = 0xfff6f8fb;
    private static final int LIGHT_DIVIDER = 0xffe7ecf3;

    private SharedPreferences prefs;
    private Handler handler;
    private LinearLayout rootLayout;
    private LinearLayout tabsBar;
    private View bottomDivider;
    private WebView web;
    private TextView titleView;
    private TextView errorBar;
    private ProgressBar progress;
    private final List<TextView> tabViews = new ArrayList<TextView>();
    private final Map<String, Integer> authAttempts = new HashMap<String, Integer>();

    private int currentTab = 0;
    private boolean settingsOpen = false;
    private boolean pageHadError = false;
    private boolean inForeground = false;
    private long lastAuthPrompt = 0L;
    private long lastBackPress = 0L;
    private Runnable autoRefreshTask;
    private Object backInvokedCallback;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        prefs = getSharedPreferences(PREF, MODE_PRIVATE);
        handler = new Handler(Looper.getMainLooper());
        migrateLegacyPasswordIfNeeded();

        getWindow().setStatusBarColor(NAVY);
        buildUi();
        applyChromeTheme();
        configureWebView();
        registerPredictiveBack();

        if (savedInstanceState != null) {
            web.restoreState(savedInstanceState);
            currentTab = savedInstanceState.getInt(KEY_TAB, 0);
            syncTabs();
            if (web.getUrl() == null && hasCredentials()) {
                loadTab(currentTab);
            }
        } else {
            currentTab = prefs.getInt(KEY_TAB, 0);
            if (currentTab < 0 || currentTab >= TABS.length) {
                currentTab = 0;
            }
            syncTabs();
            if (hasCredentials()) {
                loadTab(currentTab);
            } else {
                titleView.setText(TABS[currentTab][0]);
                showError("尚未配置账号密码，请点击 ⚙ 完成连接设置");
                showSettings(true);
            }
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        inForeground = true;
        if (web != null) {
            web.onResume();
        }
        applyAutoRefresh();
    }

    @Override
    protected void onPause() {
        inForeground = false;
        stopAutoRefresh();
        if (web != null) {
            web.onPause();
        }
        super.onPause();
    }

    @Override
    public void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        applyChromeTheme();
        syncTabs();
    }

    private void registerPredictiveBack() {
        if (Build.VERSION.SDK_INT >= 33) {
            backInvokedCallback = BackCompat33.register(this, new Runnable() {
                @Override public void run() { handleBack(); }
            });
        }
    }

    /** Isolated API 33+ helper so Android 8-12 ART never loads OnBackInvokedCallback. */
    private static final class BackCompat33 {
        static Object register(Activity activity, final Runnable onBack) {
            android.window.OnBackInvokedCallback cb = new android.window.OnBackInvokedCallback() {
                @Override public void onBackInvoked() { onBack.run(); }
            };
            activity.getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                    android.window.OnBackInvokedDispatcher.PRIORITY_DEFAULT, cb);
            return cb;
        }

        static void unregister(Activity activity, Object cb) {
            if (cb instanceof android.window.OnBackInvokedCallback) {
                activity.getOnBackInvokedDispatcher().unregisterOnBackInvokedCallback(
                        (android.window.OnBackInvokedCallback) cb);
            }
        }
    }

    // ---------------------------------------------------------------- UI ----

    private int dp(float value) {
        return (int) (value * getResources().getDisplayMetrics().density + 0.5f);
    }

    private boolean isNightMode() {
        int mode = getResources().getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK;
        return mode == Configuration.UI_MODE_NIGHT_YES;
    }

    private void applyChromeTheme() {
        boolean dark = isNightMode();
        if (rootLayout != null) {
            rootLayout.setBackgroundColor(dark ? NAVY : PAGE_BG);
        }
        if (bottomDivider != null) {
            bottomDivider.setBackgroundColor(dark ? DARK_DIVIDER : LIGHT_DIVIDER);
        }
        if (tabsBar != null) {
            tabsBar.setBackgroundColor(dark ? NAVY : Color.WHITE);
        }
        getWindow().setNavigationBarColor(dark ? NAVY : Color.WHITE);
        if (Build.VERSION.SDK_INT >= 26) {
            View decor = getWindow().getDecorView();
            int flags = decor.getSystemUiVisibility();
            if (dark) {
                flags &= ~View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR;
            } else {
                flags |= View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR;
            }
            decor.setSystemUiVisibility(flags);
        }
    }

    private void buildUi() {
        rootLayout = new LinearLayout(this);
        rootLayout.setOrientation(LinearLayout.VERTICAL);
        rootLayout.setBackgroundColor(PAGE_BG);

        LinearLayout top = new LinearLayout(this);
        top.setOrientation(LinearLayout.HORIZONTAL);
        top.setBackgroundColor(NAVY);
        top.setGravity(Gravity.CENTER_VERTICAL);
        top.setPadding(dp(6), 0, dp(6), 0);
        top.setLayoutParams(new LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, dp(50)));

        top.addView(makeNavButton("\u2039", new View.OnClickListener() {
            @Override public void onClick(View v) {
                if (web.canGoBack()) {
                    web.goBack();
                } else {
                    Toast.makeText(MainActivity.this, "已在首页", Toast.LENGTH_SHORT).show();
                }
            }
        }));

        titleView = new TextView(this);
        titleView.setText("Entropy 控制台");
        titleView.setTextColor(Color.WHITE);
        titleView.setTextSize(16);
        titleView.setGravity(Gravity.CENTER_VERTICAL);
        titleView.setSingleLine(true);
        LinearLayout.LayoutParams titleLp = new LinearLayout.LayoutParams(0,
                LinearLayout.LayoutParams.MATCH_PARENT, 1f);
        titleLp.setMargins(dp(4), 0, dp(4), 0);
        titleView.setLayoutParams(titleLp);
        top.addView(titleView);

        top.addView(makeNavButton("\u21bb", new View.OnClickListener() {
            @Override public void onClick(View v) { reloadCurrent(); }
        }));
        top.addView(makeNavButton("\u2699", new View.OnClickListener() {
            @Override public void onClick(View v) { showSettings(false); }
        }));
        rootLayout.addView(top);

        progress = new ProgressBar(this, null, android.R.attr.progressBarStyleHorizontal);
        progress.setMax(100);
        progress.setLayoutParams(new LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, dp(3)));
        progress.setVisibility(View.GONE);
        rootLayout.addView(progress);

        errorBar = new TextView(this);
        errorBar.setBackgroundColor(0xfffee2e2);
        errorBar.setTextColor(0xffb91c1c);
        errorBar.setTextSize(12);
        errorBar.setPadding(dp(12), dp(8), dp(12), dp(8));
        errorBar.setVisibility(View.GONE);
        errorBar.setOnClickListener(new View.OnClickListener() {
            @Override public void onClick(View v) {
                if (!hasCredentials()) {
                    showSettings(false);
                } else {
                    reloadCurrent();
                }
            }
        });
        rootLayout.addView(errorBar);

        web = new WebView(this);
        web.setLayoutParams(new LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f));
        rootLayout.addView(web);

        bottomDivider = new View(this);
        bottomDivider.setBackgroundColor(LIGHT_DIVIDER);
        bottomDivider.setLayoutParams(new LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, dp(1)));
        rootLayout.addView(bottomDivider);

        // Bottom bar: every tab gets an equal share of the full screen width.
        tabsBar = new LinearLayout(this);
        tabsBar.setOrientation(LinearLayout.HORIZONTAL);
        tabsBar.setBackgroundColor(Color.WHITE);
        tabsBar.setLayoutParams(new LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, dp(52)));
        float tabTextSize = getResources().getConfiguration().screenWidthDp < 380 ? 10.5f : 11.5f;
        for (int i = 0; i < TABS.length; i++) {
            final int idx = i;
            TextView tab = new TextView(this);
            tab.setText(TABS[i][0]);
            tab.setTextSize(tabTextSize);
            tab.setGravity(Gravity.CENTER);
            tab.setSingleLine(true);
            tab.setIncludeFontPadding(false);
            tab.setPadding(dp(2), dp(4), dp(2), dp(4));
            LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                    0, LinearLayout.LayoutParams.MATCH_PARENT, 1f);
            lp.setMargins(dp(1), dp(4), dp(1), dp(4));
            tab.setLayoutParams(lp);
            tab.setOnClickListener(new View.OnClickListener() {
                @Override public void onClick(View v) { onTabClicked(idx); }
            });
            tabViews.add(tab);
            tabsBar.addView(tab);
        }
        rootLayout.addView(tabsBar);

        setContentView(rootLayout);
    }

    private TextView makeNavButton(String glyph, View.OnClickListener listener) {
        TextView b = new TextView(this);
        b.setText(glyph);
        b.setTextColor(Color.WHITE);
        b.setTextSize(22);
        b.setGravity(Gravity.CENTER);
        b.setPadding(dp(6), 0, dp(6), 0);
        b.setLayoutParams(new LinearLayout.LayoutParams(dp(42), dp(42)));
        b.setOnClickListener(listener);
        return b;
    }

    private void syncTabs() {
        int dimColor = isNightMode() ? DARK_TEXT_DIM : TEXT_DIM;
        for (int i = 0; i < tabViews.size(); i++) {
            TextView t = tabViews.get(i);
            GradientDrawable bg = new GradientDrawable();
            bg.setCornerRadius(dp(8));
            if (i == currentTab) {
                bg.setColor(TEAL);
                t.setTextColor(Color.WHITE);
            } else {
                bg.setColor(Color.TRANSPARENT);
                t.setTextColor(dimColor);
            }
            t.setBackground(bg);
        }
    }

    // ------------------------------------------------------------ WebView ----

    private void configureWebView() {
        WebSettings s = web.getSettings();
        s.setJavaScriptEnabled(true);
        s.setDomStorageEnabled(true);
        s.setDatabaseEnabled(true);
        s.setCacheMode(WebSettings.LOAD_DEFAULT);
        s.setUseWideViewPort(true);
        s.setLoadWithOverviewMode(true);
        s.setSupportZoom(true);
        s.setBuiltInZoomControls(true);
        s.setDisplayZoomControls(false);
        s.setAllowFileAccess(false);
        s.setAllowContentAccess(false);
        s.setMixedContentMode(WebSettings.MIXED_CONTENT_NEVER_ALLOW);
        s.setMediaPlaybackRequiresUserGesture(true);
        s.setSafeBrowsingEnabled(true);
        CookieManager.getInstance().setAcceptThirdPartyCookies(web, false);

        web.setWebViewClient(new ConsoleClient());
        web.setWebChromeClient(new ConsoleChrome());
        web.setDownloadListener(new DownloadListener() {
            @Override
            public void onDownloadStart(String url, String userAgent, String contentDisposition,
                                        String mimeType, long contentLength) {
                download(url, contentDisposition, mimeType);
            }
        });

        // Strict single-finger vertical pull-down at scrollY==0 to refresh
        // (ignores pinch-to-zoom and horizontal table scrolling).
        web.setOnTouchListener(new View.OnTouchListener() {
            private float downX;
            private float downY;
            private boolean fired;
            private boolean cancelled;

            @Override public boolean onTouch(View v, MotionEvent e) {
                switch (e.getActionMasked()) {
                    case MotionEvent.ACTION_DOWN:
                        downX = e.getX();
                        downY = e.getY();
                        fired = false;
                        cancelled = web.getScrollY() != 0;
                        break;
                    case MotionEvent.ACTION_POINTER_DOWN:
                        cancelled = true;
                        break;
                    case MotionEvent.ACTION_MOVE:
                        if (!cancelled && !fired && e.getPointerCount() == 1 && web.getScrollY() == 0) {
                            float dx = Math.abs(e.getX() - downX);
                            float dy = e.getY() - downY;
                            if (dx > dp(24) && dx > dy) {
                                cancelled = true;
                            } else if (dy > dp(110) && dy > dx * 2.0f) {
                                fired = true;
                                Toast.makeText(MainActivity.this, "正在刷新…", Toast.LENGTH_SHORT).show();
                                reloadCurrent();
                            }
                        }
                        break;
                    case MotionEvent.ACTION_UP:
                    case MotionEvent.ACTION_CANCEL:
                        cancelled = true;
                        break;
                    default:
                        break;
                }
                return false;
            }
        });
    }

    private String authRealmKey(String host, String realm) {
        return (host == null ? "" : host.toLowerCase(Locale.ROOT))
                + "|"
                + (realm == null ? "" : realm.toLowerCase(Locale.ROOT));
    }

    private final class ConsoleClient extends WebViewClient {
        @Override public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
            Uri u = request.getUrl();
            if (isSameHost(u)) {
                return false;
            }
            openExternal(u.toString());
            return true;
        }

        @Override public void onPageStarted(WebView view, String url, Bitmap favicon) {
            pageHadError = false;
            errorBar.setVisibility(View.GONE);
            progress.setVisibility(View.VISIBLE);
        }

        @Override public void onReceivedHttpAuthRequest(WebView view, HttpAuthHandler handler,
                                                        String host, String realm) {
            if (host != null && host.equalsIgnoreCase(baseHost()) && hasCredentials()) {
                String key = authRealmKey(host, realm);
                Integer prev = authAttempts.get(key);
                int tries = prev == null ? 0 : prev.intValue();
                // Allow at most one automatic attempt per (host, realm) per page load;
                // never loop infinitely when the saved password is wrong.
                if (tries < 1 && handler.useHttpAuthUsernamePassword()) {
                    authAttempts.put(key, tries + 1);
                    handler.proceed(getUser(), getPass());
                    return;
                }
                handler.cancel();
                pageHadError = true;
                showError("认证失败（401），请检查账号密码");
                promptAuth();
            } else {
                handler.cancel();
                pageHadError = true;
                showError("需要服务器账号密码（HTTP Basic Auth）");
                promptAuth();
            }
        }

        @Override public void onReceivedHttpError(WebView view, WebResourceRequest request,
                                                  WebResourceResponse errorResponse) {
            if (!request.isForMainFrame()) {
                return;
            }
            int code = errorResponse.getStatusCode();
            if (code == 401) {
                pageHadError = true;
                showError("认证失败（401），请检查账号密码");
                promptAuth();
            } else if (code == 403) {
                pageHadError = true;
                showError("访问被拒绝（403）：服务器限制了该来源");
            } else if (code >= 500) {
                pageHadError = true;
                showError("服务器错误（HTTP " + code + "）");
            }
        }

        @Override public void onReceivedError(WebView view, WebResourceRequest request,
                                              WebResourceError error) {
            if (request.isForMainFrame()) {
                pageHadError = true;
                showError("加载失败：" + error.getDescription());
            }
        }

        @Override public void onReceivedSslError(WebView view, SslErrorHandler handler,
                                                  android.net.http.SslError error) {
            handler.cancel();
            pageHadError = true;
            showError("证书校验失败，已阻止加载");
        }

        @Override public void onPageFinished(WebView view, String url) {
            progress.setVisibility(View.GONE);
            if (!pageHadError) {
                errorBar.setVisibility(View.GONE);
                authAttempts.clear();
            }
            String pageTitle = view.getTitle();
            titleView.setText(pageTitle == null || pageTitle.isEmpty()
                    ? "Entropy 控制台" : pageTitle);
            int idx = tabIndexFor(url);
            if (idx >= 0) {
                currentTab = idx;
                prefs.edit().putInt(KEY_TAB, idx).apply();
                syncTabs();
            }
        }
    }

    private final class ConsoleChrome extends WebChromeClient {
        @Override public void onProgressChanged(WebView view, int newProgress) {
            progress.setProgress(newProgress);
            progress.setVisibility(newProgress < 100 ? View.VISIBLE : View.GONE);
        }

        @Override public boolean onJsAlert(WebView view, String url, String message,
                                           final JsResult result) {
            if (isFinishing()) {
                result.confirm();
                return true;
            }
            new AlertDialog.Builder(MainActivity.this)
                    .setMessage(message)
                    .setPositiveButton("确定", new DialogInterface.OnClickListener() {
                        @Override public void onClick(DialogInterface d, int w) { result.confirm(); }
                    })
                    .setOnCancelListener(new DialogInterface.OnCancelListener() {
                        @Override public void onCancel(DialogInterface d) { result.confirm(); }
                    })
                    .show();
            return true;
        }

        @Override public boolean onJsConfirm(WebView view, String url, String message,
                                             final JsResult result) {
            if (isFinishing()) {
                result.cancel();
                return true;
            }
            new AlertDialog.Builder(MainActivity.this)
                    .setMessage(message)
                    .setPositiveButton("确定", new DialogInterface.OnClickListener() {
                        @Override public void onClick(DialogInterface d, int w) { result.confirm(); }
                    })
                    .setNegativeButton("取消", new DialogInterface.OnClickListener() {
                        @Override public void onClick(DialogInterface d, int w) { result.cancel(); }
                    })
                    .setOnCancelListener(new DialogInterface.OnCancelListener() {
                        @Override public void onCancel(DialogInterface d) { result.cancel(); }
                    })
                    .show();
            return true;
        }
    }

    private void download(String url, String contentDisposition, String mimeType) {
        try {
            Uri uri = Uri.parse(url);
            DownloadManager dm = (DownloadManager) getSystemService(Context.DOWNLOAD_SERVICE);
            DownloadManager.Request req = new DownloadManager.Request(uri);
            // Strictly attach Basic Auth ONLY for the exact configured scheme + host + port.
            if (isSameOrigin(uri) && hasCredentials()) {
                req.addRequestHeader("Authorization", basicHeader(getUser(), getPass()));
            }
            req.setNotificationVisibility(
                    DownloadManager.Request.VISIBILITY_VISIBLE_NOTIFY_COMPLETED);
            String guessed = URLUtil.guessFileName(url, contentDisposition, mimeType);
            if (guessed == null || guessed.trim().isEmpty() || "downloadfile.bin".equals(guessed)) {
                guessed = "entropy-export-" + System.currentTimeMillis() + ".csv";
            }
            String effectiveMime = (mimeType == null || mimeType.trim().isEmpty())
                    ? "text/csv" : mimeType;
            req.setMimeType(effectiveMime);
            String destDesc;
            if (Build.VERSION.SDK_INT >= 29) {
                req.setDestinationInExternalPublicDir(Environment.DIRECTORY_DOWNLOADS, guessed);
                destDesc = "下载/" + guessed;
            } else {
                // API 26-28 cannot write public Downloads without WRITE_EXTERNAL_STORAGE.
                req.setDestinationInExternalFilesDir(this, Environment.DIRECTORY_DOWNLOADS, guessed);
                destDesc = "应用下载目录/" + guessed;
            }
            dm.enqueue(req);
            Toast.makeText(this, "已开始下载到 " + destDesc, Toast.LENGTH_LONG).show();
        } catch (Exception e) {
            openExternal(url);
        }
    }

    // ---------------------------------------------------------- navigation ----

    private void onTabClicked(int idx) {
        if (idx == currentTab && web.getUrl() != null && tabIndexFor(web.getUrl()) == idx && !pageHadError) {
            web.scrollTo(0, 0);
            return;
        }
        loadTab(idx);
    }

    private void loadTab(int idx) {
        currentTab = idx;
        prefs.edit().putInt(KEY_TAB, idx).apply();
        syncTabs();
        titleView.setText(TABS[idx][0]);
        errorBar.setVisibility(View.GONE);
        pageHadError = false;
        authAttempts.clear();
        lastAuthPrompt = 0L;
        web.loadUrl(baseUrl() + TABS[idx][1]);
    }

    private void reloadCurrent() {
        errorBar.setVisibility(View.GONE);
        pageHadError = false;
        authAttempts.clear();
        lastAuthPrompt = 0L;
        if (web.getUrl() == null) {
            loadTab(currentTab);
        } else {
            web.reload();
        }
    }

    private int tabIndexFor(String url) {
        if (url == null) {
            return -1;
        }
        String path = Uri.parse(url).getPath();
        if (path == null) {
            return -1;
        }
        int best = -1;
        int bestLen = -1;
        for (int i = 0; i < TABS.length; i++) {
            String p = TABS[i][1];
            boolean match = path.equals(p)
                    || path.startsWith(p.endsWith("/") ? p : p + "/");
            if (match && p.length() > bestLen) {
                best = i;
                bestLen = p.length();
            }
        }
        return best;
    }

    private void handleBack() {
        if (web.canGoBack()) {
            web.goBack();
            return;
        }
        long now = System.currentTimeMillis();
        if (now - lastBackPress < 2000) {
            finish();
        } else {
            lastBackPress = now;
            Toast.makeText(this, "再按一次返回键退出", Toast.LENGTH_SHORT).show();
        }
    }

    @Override public boolean onKeyDown(int keyCode, KeyEvent event) {
        if (keyCode == KeyEvent.KEYCODE_BACK && event.getRepeatCount() == 0) {
            handleBack();
            return true;
        }
        return super.onKeyDown(keyCode, event);
    }

    @Override public void onBackPressed() {
        handleBack();
    }

    // ------------------------------------------------------------- settings ----

    private void showSettings(final boolean firstRun) {
        if (settingsOpen || isFinishing()) {
            return;
        }
        settingsOpen = true;

        LinearLayout form = new LinearLayout(this);
        form.setOrientation(LinearLayout.VERTICAL);
        form.setPadding(dp(20), dp(12), dp(20), dp(4));

        TextView hint = new TextView(this);
        hint.setText(firstRun
                ? "首次使用：填写控制台服务器地址与 nginx Basic Auth 账号密码。\n密码使用 Android Keystore 加密保存于本应用私有目录。"
                : "服务器地址与凭据加密保存在本机，仅用于访问你自己的控制台。");
        hint.setTextSize(12);
        hint.setTextColor(TEXT_DIM);
        hint.setPadding(0, 0, 0, dp(12));
        form.addView(hint);

        final EditText baseEt = addField(form, "服务器地址", baseUrl(), false);
        final EditText userEt = addField(form, "用户名", getUser(), false);
        final EditText passEt = addField(form, "密码", getPass(), true);

        final CheckBox showPass = new CheckBox(this);
        showPass.setText("显示密码");
        showPass.setTextSize(12);
        showPass.setOnCheckedChangeListener(new CompoundButton.OnCheckedChangeListener() {
            @Override public void onCheckedChanged(CompoundButton b, boolean checked) {
                int pos = passEt.getSelectionEnd();
                passEt.setInputType(checked
                        ? (InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD)
                        : (InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD));
                if (pos >= 0) {
                    passEt.setSelection(pos);
                }
            }
        });
        form.addView(showPass);

        final CheckBox auto = new CheckBox(this);
        auto.setText("每 60 秒自动刷新（页面本身已有 5~30 秒轮询，通常无需开启）");
        auto.setTextSize(12);
        auto.setChecked(prefs.getBoolean(KEY_AUTO, false));
        form.addView(auto);

        // Inline connection test (keeps dialog open so typos can be fixed immediately).
        LinearLayout testRow = new LinearLayout(this);
        testRow.setOrientation(LinearLayout.HORIZONTAL);
        testRow.setGravity(Gravity.CENTER_VERTICAL);
        testRow.setPadding(0, dp(8), 0, dp(4));

        final Button testBtn = new Button(this);
        testBtn.setText("测试连接");
        testBtn.setTextSize(12);
        testRow.addView(testBtn);

        final TextView testStatus = new TextView(this);
        testStatus.setTextSize(12);
        testStatus.setTextColor(TEXT_DIM);
        testStatus.setPadding(dp(10), 0, 0, 0);
        testRow.addView(testStatus);
        form.addView(testRow);

        testBtn.setOnClickListener(new View.OnClickListener() {
            @Override public void onClick(View v) {
                final String testBase = normalizeBase(baseEt.getText().toString());
                final String testUser = userEt.getText().toString().trim();
                final String testPass = passEt.getText().toString();
                testBtn.setEnabled(false);
                testStatus.setTextColor(TEXT_DIM);
                testStatus.setText("正在测试…");
                new Thread(new Runnable() {
                    @Override public void run() {
                        final String[] res = probeServer(testBase, testUser, testPass);
                        handler.post(new Runnable() {
                            @Override public void run() {
                                if (isFinishing()) return;
                                testBtn.setEnabled(true);
                                boolean ok = "1".equals(res[0]);
                                testStatus.setTextColor(ok ? TEAL : 0xffb91c1c);
                                testStatus.setText(res[1]);
                            }
                        });
                    }
                }).start();
            }
        });

        TextView tabsHint = new TextView(this);
        tabsHint.setText("\n底部导航：门户 / 套利 / 网格 / 刷量 / 清算 / 总账本 / 通知\n在页面顶部单指下拉可刷新，再点当前标签回到顶部。");
        tabsHint.setTextSize(12);
        tabsHint.setTextColor(TEXT_DIM);
        tabsHint.setPadding(0, dp(6), 0, dp(8));
        form.addView(tabsHint);

        ScrollView scroll = new ScrollView(this);
        scroll.addView(form);

        AlertDialog dialog = new AlertDialog.Builder(this)
                .setTitle(firstRun ? "连接设置（首次使用）" : "设置")
                .setView(scroll)
                .setPositiveButton("保存并重载", new DialogInterface.OnClickListener() {
                    @Override public void onClick(DialogInterface d, int w) {
                        String base = normalizeBase(baseEt.getText().toString());
                        String user = userEt.getText().toString().trim();
                        String pass = passEt.getText().toString();
                        prefs.edit()
                                .putString(KEY_BASE, base)
                                .putString(KEY_USER, user)
                                .putBoolean(KEY_AUTO, auto.isChecked())
                                .apply();
                        savePass(pass);
                        applyAutoRefresh();
                        // Clear WebView's cached HTTP Basic Auth so updated credentials take effect immediately.
                        WebViewDatabase.getInstance(MainActivity.this).clearHttpAuthUsernamePassword();
                        authAttempts.clear();
                        loadTab(currentTab);
                    }
                })
                .setNegativeButton("取消", null)
                .setOnDismissListener(new DialogInterface.OnDismissListener() {
                    @Override public void onDismiss(DialogInterface d) { settingsOpen = false; }
                })
                .create();
        dialog.show();
    }

    private String[] probeServer(String base, String user, String pass) {
        String[] paths = {"/ledger/health", "/health"};
        String lastErr = "无响应";
        for (int i = 0; i < paths.length; i++) {
            HttpURLConnection conn = null;
            try {
                URL u = new URL(base + paths[i]);
                conn = (HttpURLConnection) u.openConnection();
                conn.setConnectTimeout(8000);
                conn.setReadTimeout(8000);
                conn.setInstanceFollowRedirects(false);
                conn.setRequestMethod("GET");
                if (!user.isEmpty() && !pass.isEmpty()) {
                    conn.setRequestProperty("Authorization", basicHeader(user, pass));
                }
                int code = conn.getResponseCode();
                if (code >= 200 && code < 300) {
                    return new String[]{"1", "连接成功（HTTP " + code + "）"};
                }
                if (code == 401) {
                    return new String[]{"0", "认证失败（401）：账号密码有误"};
                }
                if (code == 403) {
                    return new String[]{"0", "访问被拒绝（403）：请检查来源白名单"};
                }
                lastErr = "HTTP " + code;
            } catch (Exception e) {
                lastErr = e.getMessage() != null ? e.getMessage() : e.getClass().getSimpleName();
            } finally {
                if (conn != null) {
                    conn.disconnect();
                }
            }
        }
        return new String[]{"0", "连接失败：" + lastErr};
    }

    private EditText addField(LinearLayout parent, String label, String value, boolean password) {
        TextView tv = new TextView(this);
        tv.setText(label);
        tv.setTextSize(12);
        tv.setTextColor(TEXT_DIM);
        parent.addView(tv);
        EditText et = new EditText(this);
        et.setText(value);
        et.setTextSize(14);
        et.setSingleLine(true);
        if (password) {
            et.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        } else {
            et.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
        }
        parent.addView(et);
        return et;
    }

    private void promptAuth() {
        long now = System.currentTimeMillis();
        if (now - lastAuthPrompt < 10000) {
            return;
        }
        lastAuthPrompt = now;
        showSettings(!hasCredentials());
    }

    private void showError(String msg) {
        errorBar.setText("\u26a0 " + msg + "   ·   点击此处重试，⚙ 可修改设置");
        errorBar.setVisibility(View.VISIBLE);
    }

    private void openExternal(String url) {
        try {
            Intent i = new Intent(Intent.ACTION_VIEW, Uri.parse(url));
            i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            startActivity(i);
        } catch (Exception e) {
            Toast.makeText(this, "无法打开链接：" + url, Toast.LENGTH_SHORT).show();
        }
    }

    // --------------------------------------------------- Keystore helpers ----

    private SecretKey getOrCreateSecretKey() throws Exception {
        KeyStore ks = KeyStore.getInstance("AndroidKeyStore");
        ks.load(null);
        if (ks.containsAlias(KEYSTORE_ALIAS)) {
            KeyStore.Entry entry = ks.getEntry(KEYSTORE_ALIAS, null);
            if (entry instanceof KeyStore.SecretKeyEntry) {
                return ((KeyStore.SecretKeyEntry) entry).getSecretKey();
            }
        }
        KeyGenerator kg = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
        KeyGenParameterSpec spec = new KeyGenParameterSpec.Builder(
                KEYSTORE_ALIAS,
                KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build();
        kg.init(spec);
        return kg.generateKey();
    }

    private void migrateLegacyPasswordIfNeeded() {
        String legacy = prefs.getString(KEY_PASS_LEGACY, "");
        if (!legacy.isEmpty() && prefs.getString(KEY_PASS_ENC, "").isEmpty()) {
            savePass(legacy);
        }
    }

    private void savePass(String plain) {
        if (plain == null || plain.isEmpty()) {
            prefs.edit().remove(KEY_PASS_ENC).remove(KEY_PASS_LEGACY).apply();
            return;
        }
        try {
            SecretKey key = getOrCreateSecretKey();
            Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
            cipher.init(Cipher.ENCRYPT_MODE, key);
            byte[] iv = cipher.getIV();
            byte[] ct = cipher.doFinal(plain.getBytes(StandardCharsets.UTF_8));
            String encoded = "v1:"
                    + Base64.encodeToString(iv, Base64.NO_WRAP)
                    + ":"
                    + Base64.encodeToString(ct, Base64.NO_WRAP);
            prefs.edit()
                    .putString(KEY_PASS_ENC, encoded)
                    .remove(KEY_PASS_LEGACY)
                    .apply();
        } catch (Exception e) {
            // Fallback on devices with broken Keystore implementation.
            prefs.edit()
                    .putString(KEY_PASS_LEGACY, plain)
                    .remove(KEY_PASS_ENC)
                    .apply();
        }
    }

    private String getPass() {
        String enc = prefs.getString(KEY_PASS_ENC, "");
        if (enc.startsWith("v1:")) {
            try {
                String[] parts = enc.split(":", 3);
                if (parts.length == 3) {
                    byte[] iv = Base64.decode(parts[1], Base64.NO_WRAP);
                    byte[] ct = Base64.decode(parts[2], Base64.NO_WRAP);
                    SecretKey key = getOrCreateSecretKey();
                    Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
                    cipher.init(Cipher.DECRYPT_MODE, key, new GCMParameterSpec(128, iv));
                    return new String(cipher.doFinal(ct), StandardCharsets.UTF_8);
                }
            } catch (Exception ignored) {
                return "";
            }
        }
        return prefs.getString(KEY_PASS_LEGACY, "");
    }

    private String getUser() {
        return prefs.getString(KEY_USER, "");
    }

    // --------------------------------------------------------------- helpers ----

    private String baseUrl() {
        return normalizeBase(prefs.getString(KEY_BASE, DEFAULT_BASE));
    }

    private String normalizeBase(String raw) {
        String s = raw == null ? "" : raw.trim();
        if (s.isEmpty()) {
            s = DEFAULT_BASE;
        }
        if (!s.startsWith("http://") && !s.startsWith("https://")) {
            s = "https://" + s;
        }
        while (s.endsWith("/") && s.length() > "https://".length()) {
            s = s.substring(0, s.length() - 1);
        }
        return s;
    }

    private String baseHost() {
        return Uri.parse(baseUrl()).getHost();
    }

    private int effectivePort(Uri u) {
        int port = u.getPort();
        if (port > 0) {
            return port;
        }
        return "https".equalsIgnoreCase(u.getScheme()) ? 443 : 80;
    }

    private boolean isSameOrigin(Uri u) {
        if (u == null) {
            return false;
        }
        Uri base = Uri.parse(baseUrl());
        if (u.getScheme() == null || base.getScheme() == null
                || u.getHost() == null || base.getHost() == null) {
            return false;
        }
        return u.getScheme().equalsIgnoreCase(base.getScheme())
                && u.getHost().equalsIgnoreCase(base.getHost())
                && effectivePort(u) == effectivePort(base);
    }

    private boolean isSameHost(Uri u) {
        if (u == null) {
            return false;
        }
        String h = u.getHost();
        String base = baseHost();
        if (h == null || base == null) {
            return false;
        }
        String scheme = u.getScheme();
        return h.equalsIgnoreCase(base)
                && ("http".equalsIgnoreCase(scheme) || "https".equalsIgnoreCase(scheme));
    }

    private boolean hasCredentials() {
        return !getUser().isEmpty() && !getPass().isEmpty();
    }

    private String basicHeader(String user, String pass) {
        String raw = user + ":" + pass;
        return "Basic " + Base64.encodeToString(raw.getBytes(StandardCharsets.UTF_8), Base64.NO_WRAP);
    }

    private void stopAutoRefresh() {
        if (autoRefreshTask != null) {
            handler.removeCallbacks(autoRefreshTask);
            autoRefreshTask = null;
        }
    }

    private void applyAutoRefresh() {
        stopAutoRefresh();
        if (!inForeground || !prefs.getBoolean(KEY_AUTO, false)) {
            return;
        }
        autoRefreshTask = new Runnable() {
            @Override public void run() {
                if (inForeground && !isFinishing() && web != null && web.getUrl() != null) {
                    web.reload();
                }
                if (inForeground) {
                    handler.postDelayed(this, 60000L);
                }
            }
        };
        handler.postDelayed(autoRefreshTask, 60000L);
    }

    @Override protected void onSaveInstanceState(Bundle outState) {
        super.onSaveInstanceState(outState);
        if (web != null) {
            web.saveState(outState);
        }
        outState.putInt(KEY_TAB, currentTab);
    }

    @Override protected void onDestroy() {
        stopAutoRefresh();
        if (Build.VERSION.SDK_INT >= 33 && backInvokedCallback != null) {
            BackCompat33.unregister(this, backInvokedCallback);
            backInvokedCallback = null;
        }
        if (web != null) {
            ViewGroup parent = (ViewGroup) web.getParent();
            if (parent != null) {
                parent.removeView(web);
            }
            web.stopLoading();
            web.loadUrl("about:blank");
            web.clearHistory();
            web.destroy();
            web = null;
        }
        super.onDestroy();
    }
}
