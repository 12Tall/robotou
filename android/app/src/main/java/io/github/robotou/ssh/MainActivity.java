package io.github.robotou.ssh;

import android.app.AlertDialog;
import android.graphics.Insets;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.view.View;
import android.view.WindowInsets;
import android.webkit.WebMessage;
import android.webkit.WebMessagePort;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.FrameLayout;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;
import java.io.ByteArrayInputStream;
import java.io.IOException;

public final class MainActivity extends SshActivity {
    private static final String ORIGIN = "https://appassets.androidplatform.net";
    private static final String PAGE = ORIGIN + "/index.html";
    private WebView web;
    private WebMessagePort port;
    @android.annotation.SuppressLint("SetJavaScriptEnabled")
    @Override protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        FrameLayout frame = new FrameLayout(this);
        if (Build.VERSION.SDK_INT >= 30) {
            getWindow().setDecorFitsSystemWindows(false);
            frame.setOnApplyWindowInsetsListener((v, insets) -> {
                Insets area = insets.getInsets(WindowInsets.Type.systemBars()
                        | WindowInsets.Type.displayCutout() | WindowInsets.Type.ime());
                v.setPadding(area.left, area.top, area.right, area.bottom);
                return WindowInsets.CONSUMED;
            });
        }
        web = new WebView(this);
        web.setBackgroundColor(0xff10151b);
        web.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS);
        frame.addView(web);
        setContentView(frame);
        WebSettings settings = web.getSettings();
        settings.setAllowContentAccess(false);
        settings.setAllowFileAccess(false);
        // Only bundled files can be served. Navigation, file URLs and remote resources are blocked.
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        settings.setMixedContentMode(WebSettings.MIXED_CONTENT_NEVER_ALLOW);
        web.setWebViewClient(new WebViewClient() {
            @Override public boolean onRenderProcessGone(WebView view, android.webkit.RenderProcessGoneDetail detail) {
                if (view == web) {
                    releaseUi();
                    if (!isFinishing() && !isDestroyed()) {
                        new AlertDialog.Builder(MainActivity.this)
                                .setMessage(R.string.renderer_gone)
                                .setPositiveButton(R.string.reopen, (d,w) -> recreate())
                                .setNegativeButton(android.R.string.cancel, (d,w) -> finish())
                                .setOnCancelListener(d -> finish()).show();
                    }
                }
                return true;
            }
            @Override public boolean shouldOverrideUrlLoading(WebView v, WebResourceRequest r) {
                return true;
            }
            @Override public WebResourceResponse shouldInterceptRequest(WebView v, WebResourceRequest r) {
                Uri url = r.getUrl();
                String path = url.getPath();
                if (path != null && url.toString().equals(ORIGIN + path)
                        && path.matches("/[a-zA-Z0-9_.-]+[.](html|css|js|png)")) {
                    String mime = path.endsWith(".js") ? "application/javascript"
                            : path.endsWith(".css") ? "text/css"
                            : path.endsWith(".png") ? "image/png" : "text/html";
                    try {
                        return new WebResourceResponse(mime, "UTF-8", getAssets().open(path.substring(1)));
                    } catch (IOException ignored) {}
                }
                return new WebResourceResponse("text/plain", "UTF-8", 403, "Blocked", null,
                        new ByteArrayInputStream(new byte[0]));
            }
            @Override public void onPageFinished(WebView v, String url) {
                if (v != web || !PAGE.equals(url) || port != null) return;
                WebMessagePort[] pair = v.createWebMessageChannel();
                port = pair[0];
                port.setWebMessageCallback(new WebMessagePort.WebMessageCallback() {
                    @Override public void onMessage(WebMessagePort p, WebMessage msg) {
                        try { receive(new JSONObject(msg.getData())); }
                        catch (JSONException | IllegalArgumentException invalid) { /* malformed UI event */ }
                    }
                });
                v.postWebMessage(new WebMessage("ready", new WebMessagePort[]{pair[1]}), Uri.parse(ORIGIN));
            }
        });
        web.loadUrl(PAGE);
        if (Build.VERSION.SDK_INT >= 33) {
            getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                    android.window.OnBackInvokedDispatcher.PRIORITY_DEFAULT, this::onBackPressed);
        }
    }

    @Override protected void post(String action, String id, String value) {
        // The legacy WebView only understands the original disconnected state.
        if ("state".equals(action) && ("finished".equals(value) || "failed".equals(value))) value = "offline";
        if (port != null) port.postMessage(new WebMessage(new JSONArray().put(action).put(id).put(value).toString()));
    }

    @Override protected void output(String id, byte[] data) {
        post("output", id, java.util.Base64.getEncoder().encodeToString(data));
    }

    @SuppressWarnings("deprecation")
    @Override public void onBackPressed() {
        if (port == null) moveTaskToBack(true);
        else post("back", "", "");
    }

    private void releaseUi() {
        if (port != null) port.close();
        port = null;
        closeConnections();
        if (web != null) {
            if (web.getParent() instanceof android.view.ViewGroup container) container.removeView(web);
            web.destroy();
            web = null;
        }
    }

    @Override protected void onDestroy() {
        releaseUi();
        super.onDestroy();
    }
}
