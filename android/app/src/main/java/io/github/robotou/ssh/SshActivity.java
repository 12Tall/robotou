package io.github.robotou.ssh;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Intent;
import android.content.SharedPreferences;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.text.InputType;
import android.view.View;
import android.view.WindowManager;
import android.widget.EditText;
import android.widget.CheckBox;
import android.widget.LinearLayout;
import android.widget.Toast;

import org.json.JSONException;
import org.json.JSONObject;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.HashMap;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;

abstract class SshActivity extends Activity {
    private static final int PICK_KEY = 31;
    private final Map<String, SshConnection> tabs = new HashMap<>();
    private SharedPreferences pins;
    // Only the native app enables local storage. Web content has no access.
    protected CredentialStore credentials;

    protected void pinForgotten(String endpoint) {}

    private JSONObject choosing;
    private ClipboardManager clipboard;

    @Override protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        // Allow user screenshots. The password/passphrase dialog protects its own window.
        if (Build.VERSION.SDK_INT >= 33) setRecentsScreenshotEnabled(false);
        pins = getSharedPreferences("pins", MODE_PRIVATE);
        clipboard = getSystemService(ClipboardManager.class);
    }

    protected abstract void post(String action, String id, String value);
    protected abstract void output(String id, byte[] bytes);

    protected final SshConnection connection(String id) { return tabs.get(id); }

    protected final boolean trusted(SshConnection connection) {
        return connection != null && connection.trustedBy(endpoint -> pins.getString(endpoint, null));
    }

    protected final void consumed(String id) {
        SshConnection connection = tabs.get(id);
        if (connection != null) connection.consumed();
    }

    protected final void sendBytes(String id, byte[] bytes) {
        SshConnection connection = tabs.get(id);
        if (connection != null) connection.send(bytes);
    }

    protected final void receive(JSONObject m) throws JSONException {
        String id = m.optString("id");
        SshConnection tab = tabs.get(id);
        switch (m.getString("action")) {
            case "open" -> {
                if (!id.matches("[a-f0-9]{32}") || tab != null || choosing != null || tabs.size() >= 8) {
                    post("state", id, "busy");
                    return;
                }
                String endpoint=SshConnection.endpoint(m.getString("host"),m.getInt("port"));
                if (credentials!=null && credentials.has(m.optString("profile")) && pins.contains(endpoint)) {
                    connect(m,null,null,false);
                } else if (m.optBoolean("automatic")) {
                    post("state",id,"unlock");
                } else if (m.optBoolean("key")) {
                    choosing = m;
                    Intent pick = new Intent(Intent.ACTION_OPEN_DOCUMENT).setType("*/*")
                            .addCategory(Intent.CATEGORY_OPENABLE);
                    try { startActivityForResult(pick, PICK_KEY); }
                    catch (android.content.ActivityNotFoundException e) {
                        choosing = null;
                        post("state", id, "invalidKey");
                    }
                } else password(m, null);
            }
            case "data" -> {
                if (tab != null) tab.send(m.getString("data").getBytes(StandardCharsets.UTF_8));
            }
            case "ack" -> { if (tab != null) tab.consumed(); }
            case "size" -> { if (tab != null) tab.resize(m.getInt("cols"), m.getInt("rows")); }
            case "detach" -> {
                tabs.remove(id);
                if (tab != null) new Thread(tab::close).start();
            }
            case "forget" -> {
                String address = SshConnection.endpoint(m.getString("host"), m.getInt("port"));
                new AlertDialog.Builder(this).setTitle(getString(R.string.forget, address))
                        .setMessage(R.string.forget_note).setNegativeButton(android.R.string.cancel, null)
                        .setPositiveButton(R.string.forget_action, (d, w) -> {
                            pins.edit().remove(address).apply();
                            pinForgotten(address);
                            post("forgot", id, "");
                        }).show();
            }
            case "paste" -> {
                if (tab == null) return;
                ClipData clip = clipboard.getPrimaryClip();
                if (clip == null || clip.getItemCount() == 0 || clip.getItemAt(0).getText() == null) {
                    post("emptyClip", id, "");
                    return;
                }
                String text = clip.getItemAt(0).getText().toString();
                if (text.length() > 65536) { post("largeClip", id, ""); return; }
                new AlertDialog.Builder(this).setTitle(getString(R.string.paste, m.getString("label")))
                        .setMessage(text).setNegativeButton(android.R.string.cancel, null)
                        .setPositiveButton(R.string.paste_action, (d, w) -> {
                            if (tabs.get(id) == tab) post("paste", id, text);
                        }).show();
            }
            case "copy" -> {
                String text = m.getString("data");
                if (!text.isEmpty() && text.length() <= 65536) {
                    clipboard.setPrimaryClip(ClipData.newPlainText("robotou", text));
                    if (Build.VERSION.SDK_INT < 33) Toast.makeText(this, R.string.copied, Toast.LENGTH_SHORT).show();
                }
            }
            case "background" -> moveTaskToBack(true);
        }
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if (request != PICK_KEY || choosing == null) return;
        JSONObject m = choosing;
        choosing = null;
        Uri uri = data == null ? null : data.getData();
        if (result == RESULT_OK && uri != null && "content".equals(uri.getScheme())) password(m, uri);
        else post("state", m.optString("id"), "cancelled");
    }

    private void password(JSONObject m, Uri selected) {
        EditText field = new EditText(this);
        field.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        field.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);
        field.setSingleLine();
        field.setHint(selected == null ? R.string.password : R.string.passphrase);
        String id = m.optString("id");
        String title = m.optString("user") + "@" + m.optString("host") + ":" + m.optInt("port");
        CheckBox remember = new CheckBox(this);
        remember.setText(selected == null ? R.string.save_password : R.string.save_key);
        LinearLayout layout=new LinearLayout(this);
        layout.setOrientation(LinearLayout.VERTICAL);
        layout.addView(field);
        if (credentials != null) layout.addView(remember);
        AlertDialog dialog = new AlertDialog.Builder(this).setTitle(title).setView(layout)
                .setOnCancelListener(d -> post("state", id, "cancelled"))
                .setNegativeButton(android.R.string.cancel, (d, w) -> d.cancel())
                .setPositiveButton(R.string.connect, (d, w) -> {
                    byte[] secret = field.getText().toString().getBytes(StandardCharsets.UTF_8);
                    field.getText().clear();
                    connect(m, selected, secret, remember.isChecked());
                }).create();
        dialog.getWindow().addFlags(WindowManager.LayoutParams.FLAG_SECURE);
        dialog.getWindow().setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_VISIBLE);
        field.requestFocus();
        dialog.show();
        field.setOnEditorActionListener((v, action, e) -> {
            if (dialog.isShowing()) dialog.getButton(AlertDialog.BUTTON_POSITIVE).performClick();
            return true;
        });
    }

    private byte[] readSelected(Uri uri) throws IOException {
        try (InputStream stream = getContentResolver().openInputStream(uri)) {
            if (stream == null) throw new IOException();
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] buffer = new byte[4096];
            int count;
            while ((count = stream.read(buffer)) >= 0) {
                if (out.size() + count > 65536) throw new IOException();
                out.write(buffer, 0, count);
            }
            if (out.size() == 0) throw new IOException();
            return out.toByteArray();
        }
    }

    private void connect(JSONObject m, Uri selected, byte[] supplied, boolean remember) {
        String id = m.optString("id");
        String profile = m.optString("profile");
        boolean stored = supplied==null;
        long version = credentials==null ? 0 : credentials.revision(profile);
        // Only native profiles can opt in. WebView messages always require confirmation.
        boolean autoInstall = credentials != null && m.optBoolean("autoInstall")
                && "robotou".equals(m.optString("mode")) && !m.optBoolean("resume");
        boolean device = stored && credentials.usesDeviceKey(profile);
        String binding = CredentialStore.binding(m, profile, device);
        class Listener implements SshConnection.Events, RobotouServer.Dialogs {
            SshConnection connection;
            boolean changed;
            String pending;
            boolean saveFailed;
            @Override public boolean trust(String endpoint, String fingerprint) {
                CompletableFuture<Boolean> decision = new CompletableFuture<>();
                runOnUiThread(() -> {
                    if (tabs.get(id) != connection || isFinishing() || isDestroyed()) {
                        decision.complete(false);
                        return;
                    }
                    String previous = pins.getString(endpoint, null);
                    if (stored && (previous == null || credentials.revision(profile)!=version)) {
                        decision.complete(false);
                        return;
                    }
                    if (previous != null) {
                        changed = !previous.equals(fingerprint);
                        decision.complete(!changed);
                        return;
                    }
                    new AlertDialog.Builder(SshActivity.this).setTitle(R.string.fingerprint)
                            .setMessage(getString(R.string.confirm, endpoint, fingerprint)
                                    + (autoInstall ? "\n\n" + getString(R.string.auto_install) : ""))
                            .setNegativeButton(android.R.string.cancel, (d, w) -> decision.complete(false))
                            .setOnCancelListener(d -> decision.complete(false))
                            .setPositiveButton(R.string.trust, (d, w) -> {
                                String current = pins.getString(endpoint, fingerprint);
                                changed = !current.equals(fingerprint);
                                if (tabs.get(id) != connection || decision.isDone() || changed) {
                                    decision.complete(false);
                                    return;
                                }
                                pins.edit().putString(endpoint, fingerprint).apply();
                                decision.complete(true);
                            }).show();
                });
                try { return decision.get(90, TimeUnit.SECONDS); }
                catch (Exception cancelled) { decision.cancel(false); return false; }
            }
            private int ask(String title, String message, String[] items) {
                CompletableFuture<Integer> answer = new CompletableFuture<>();
                runOnUiThread(() -> {
                    if (tabs.get(id) != connection || isFinishing() || isDestroyed()) {
                        answer.complete(-1);
                        return;
                    }
                    AlertDialog.Builder dialog = new AlertDialog.Builder(SshActivity.this)
                            .setTitle(title)
                            .setNegativeButton(android.R.string.cancel, (d,w) -> answer.complete(-1))
                            .setOnCancelListener(d -> answer.complete(-1));
                    if (items != null)
                        dialog.setItems(items, (d,i) -> answer.complete(i));
                    else dialog.setMessage(message).setPositiveButton(R.string.install,
                            (d,w) -> answer.complete(0));
                    dialog.show();
                });
                try { return answer.get(120, TimeUnit.SECONDS); }
                catch (Exception e) { answer.cancel(false); return -1; }
            }
            @Override public InputStream approveInstall(String arch, String asset) throws IOException {
                String target = m.optString("user")+"@"+m.optString("host")+":"+m.optInt("port");
                if (!autoInstall && ask(getString(R.string.setup), getString(R.string.setup_note, target, arch), null) != 0)
                    return null;
                return getAssets().open("servers/" + asset + ".payload");
            }
            @Override public String choose(java.util.List<RobotouServer.Entry> entries, String fresh) {
                String[] items = new String[entries.size()+1];
                items[0] = getString(R.string.create);
                for (int i=0; i<entries.size(); ++i) {
                    RobotouServer.Entry entry = entries.get(i);
                    items[i+1] = entry.name + "\n" + getString(R.string.clients, entry.clients);
                }
                int which = ask(getString(R.string.select_session, m.optString("host")), null, items);
                if (which < 0) return null;
                return which == 0 ? fresh : entries.get(which-1).name;
            }
            @Override public void selected(String name) {
                runOnUiThread(() -> {
                    if (tabs.get(id) == connection) post("selected", id, name);
                });
            }
            @Override public void installing() { state("installing"); }
            @Override public void state(String value) {
                runOnUiThread(() -> {
                    if (tabs.get(id) != connection) return;
                    if (!value.equals("connecting") && !value.equals("opening")
                            && !value.equals("online") && !value.equals("installing")) tabs.remove(id);
                    if (value.equals("online") && remember) {
                        if (saveFailed || pending==null || !credentials.publish(profile,version,pending))
                            post("saveFailed",id,"");
                        pending=null;
                    }
                    post("state", id, changed ? "changed" : value);
                });
            }
            @Override public void output(byte[] data) {
                runOnUiThread(() -> {
                    if (tabs.get(id) == connection) SshActivity.this.output(id, data);
                });
            }
        }
        Listener listener = new Listener();
        SshConnection ssh;
        try {
            ssh = new SshConnection(m.optString("host"), m.optInt("port"), m.optString("user"), listener);
        } catch (IllegalArgumentException bad) {
            if(supplied!=null) Arrays.fill(supplied, (byte) 0);
            post("state", id, "offline");
            return;
        }
        listener.connection = ssh;
        tabs.put(id, ssh);
        ssh.keepAlive(m.optInt("keepAlive", 15));
        ssh.resize(m.optInt("cols", 80), m.optInt("rows", 24));
        new Thread(() -> {
            byte[] secret=supplied;
            byte[] key=null;
            try {
                if (stored) {
                    try {
                        byte[][] pair=credentials.read(device ? "device."+profile : profile,binding,device || m.optBoolean("key"));
                        secret=pair[0];
                        key=pair[1];
                    } catch (Exception unavailable) {
                        listener.state("unlock");
                        ssh.close();
                        return;
                    }
                } else {
                    if (selected!=null) key=readSelected(selected);
                    if (remember) {
                        try {listener.pending=CredentialStore.seal(binding,secret,key);}
                        catch (Exception unavailable) {listener.saveFailed=true;}
                    }
                }
                String mode = m.optString("mode");
                ssh.run(secret, key, mode.equals("plain") ? null : id, m.optBoolean("resume"),
                        mode.equals("robotou") ? listener : null, m.optString("remote"));
            } catch (IOException | SecurityException bad) {
                listener.state("invalidKey");
                ssh.close();
            } finally {
                if(secret!=null)Arrays.fill(secret,(byte)0);
                if(key!=null)Arrays.fill(key,(byte)0);
            }
        }, "ssh-session").start();
    }


    protected final void closeConnections() {
        choosing = null;
        for (SshConnection connection : tabs.values()) new Thread(connection::close).start();
        tabs.clear();
    }

    @Override protected void onDestroy() {
        closeConnections();
        super.onDestroy();
    }
}
