package io.github.robotou.ssh;

import com.jcraft.jsch.Channel;
import com.jcraft.jsch.ChannelExec;
import com.jcraft.jsch.ChannelShell;
import com.jcraft.jsch.HostKey;
import com.jcraft.jsch.HostKeyRepository;
import com.jcraft.jsch.JSch;
import com.jcraft.jsch.JSchException;
import com.jcraft.jsch.Session;
import com.jcraft.jsch.UserInfo;
import java.io.InputStream;
import java.io.OutputStream;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.Arrays;
import java.util.Base64;
import java.util.Locale;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.Semaphore;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;

/** One transport and PTY per tab. The UI never waits for network I/O. */
final class SshConnection implements AutoCloseable {
    interface Events {
        boolean trust(String endpoint, String fingerprint);
        void state(String state);
        void output(byte[] data);
    }

    static String endpoint(String host, int port) {
        if (host.isEmpty() || host.length() > 253 || !host.matches("[a-zA-Z0-9_.:%-]+")
                || host.startsWith("-") || port < 1 || port > 65535)
            throw new IllegalArgumentException("endpoint");
        return "[" + host.toLowerCase(Locale.ROOT) + "]:" + port;
    }

    private final Events events;
    private final String host, user, endpoint;
    private final int port;
    private final ThreadPoolExecutor writer = new ThreadPoolExecutor(1, 1, 0, TimeUnit.SECONDS,
            new ArrayBlockingQueue<>(128), new ThreadPoolExecutor.AbortPolicy());
    // Cap outstanding terminal output until xterm has parsed it.
    private final Semaphore window = new Semaphore(12);
    private volatile boolean stopped;
    private volatile Session session;
    private volatile Channel channel;
    private volatile OutputStream input;
    private volatile int cols = 80, rows = 24;
    private volatile boolean refused;
    private volatile String verifiedFingerprint;

    SshConnection(String host, int port, String user, Events events) {
        this.endpoint = endpoint(host, port);
        if (user.trim().isEmpty() || user.length() > 128 || user.matches("(?s).*\\p{Cntrl}.*"))
            throw new IllegalArgumentException("user");
        this.host = host;
        this.port = port;
        this.user = user;
        this.events = events;
    }

    private final class Pins implements HostKeyRepository {
        public int check(String ignored, byte[] key) {
            try {
                byte[] hash = MessageDigest.getInstance("SHA-256").digest(key);
                String fp = "SHA256:" + Base64.getEncoder().withoutPadding().encodeToString(hash);
                if (!stopped && events.trust(endpoint, fp)) {
                    verifiedFingerprint = fp;
                    return OK;
                }
                refused = true;
                return CHANGED;
            } catch (NoSuchAlgorithmException impossible) {
                throw new AssertionError(impossible);
            }
        }
        public String getKnownHostsRepositoryID() { return "robotou"; }
        public HostKey[] getHostKey() { return new HostKey[0]; }
        public HostKey[] getHostKey(String host, String type) { return getHostKey(); }
        public void add(HostKey host, UserInfo ui) { throw new UnsupportedOperationException(); }
        public void remove(String host, String type) { throw new UnsupportedOperationException(); }
        public void remove(String host, String type, byte[] key) { throw new UnsupportedOperationException(); }
    }

    static String command(String id, boolean resume) {
        // The only variable sent to the login shell is a generated, validated ID.
        if (!id.matches("[a-f0-9]{32}")) throw new IllegalArgumentException("session");
        String name = "robotou-" + id;
        String check = "command -v tmux >/dev/null 2>&1 || exit 91; ";
        if (resume) return check + "tmux has-session -t =" + name
                + " 2>/dev/null || exit 92; exec tmux attach-session -t =" + name;
        return check + "exec tmux new-session -s " + name;
    }

    void run(byte[] secret, byte[] key, String persistentId, boolean resume) {
        run(secret, key, persistentId, resume, null, null);
    }

    void run(byte[] secret, byte[] key, String persistentId, boolean resume,
             RobotouServer.Dialogs dialogs, String previous) {
        run(secret,key,persistentId,resume,dialogs,previous,null);
    }

    void run(byte[] secret, byte[] key, String persistentId, boolean resume,
             RobotouServer.Dialogs dialogs, String previous, SessionShutdown shutdown) {
        JSch client = new JSch();
        String end = "offline";
        try {
            if (stopped) return;
            events.state("connecting");
            client.setHostKeyRepository(new Pins());
            Session s = client.getSession(user, host, port);
            session = s;
            s.setConfig("StrictHostKeyChecking", "yes");
            s.setConfig("PreferredAuthentications", key == null ? "password" : "publickey");
            if (key == null) s.setPassword(secret);
            else {
                end = "invalidKey";
                client.addIdentity("selected", key, null, secret.length == 0 ? null : secret);
                end = "offline";
            }
            s.setServerAliveInterval(interval);
            s.setServerAliveCountMax(3);
            if (stopped) return;
            s.connect(20000);
            Arrays.fill(secret, (byte) 0);
            if (key != null) Arrays.fill(key, (byte) 0);
            if (stopped) return;
            if (shutdown != null) {
                // Authenticate a detached session for a control-only request. Never
                // start a PTY, install software or create a missing session here.
                shutdown.execute(s);
                end = "ended";
                return;
            }
            Channel ch;
            if (persistentId == null) {
                ChannelShell shell = (ChannelShell) s.openChannel("shell");
                shell.setPtyType("xterm-256color", cols, rows, 0, 0);
                ch = shell;
            } else {
                String command = dialogs == null ? command(persistentId, resume)
                        : new RobotouServer(s, dialogs).prepare(persistentId, previous, resume);
                if (stopped) return;
                ChannelExec exec = (ChannelExec) s.openChannel("exec");
                exec.setPty(true);
                exec.setPtyType("xterm-256color", cols, rows, 0, 0);
                exec.setCommand(command);
                ch = exec;
            }
            channel = ch;
            InputStream stream = ch.getInputStream();
            OutputStream sink = ch.getOutputStream();
            if (persistentId != null) events.state("opening");
            ch.connect(15000);
            if (stopped) return;
            input = sink;
            setSize();
            events.state("online");
            byte[] buffer = new byte[8192];
            int count;
            while (!stopped && (count = stream.read(buffer)) != -1) {
                window.acquire();
                if (!stopped) events.output(Arrays.copyOf(buffer, count));
            }
            if (!stopped) {
                // SSH permits EOF before the exit-status request.
                for (int i = 0; i < 50 && !stopped && !ch.isClosed() && ch.getExitStatus() < 0; i++)
                    Thread.sleep(20);
                if (persistentId != null && dialogs == null) {
                    if (ch.getExitStatus() == 91) end = "noTmux";
                    if (ch.getExitStatus() == 92) end = "missing";
                } else if (persistentId == null && ch.getExitStatus() >= 0) {
                    end = ch.getExitStatus() == 0 ? "finished" : "failed";
                }
            }
        } catch (RobotouServer.Failure failure) {
            end = failure.state;
        } catch (JSchException ex) {
            if (refused) end = "untrusted";
            else if (String.valueOf(ex.getMessage()).contains("Auth fail")) end = "authFailed";
            else if (String.valueOf(ex.getMessage()).contains("Algorithm negotiation")) end = "algorithm";
        } catch (InterruptedException interrupted) {
            Thread.currentThread().interrupt();
        } catch (Exception error) {
            // No remote banners, account details or exception messages enter the log.
            end = "offline";
        } finally {
            Arrays.fill(secret, (byte) 0);
            if (key != null) Arrays.fill(key, (byte) 0);
            // A successful kill can close the PTY before its separate exec
            // channel has finished checking the server response.
            synchronized (this) {
                if (!stopped) events.state(end);
                close();
            }
            try { client.removeAllIdentity(); } catch (JSchException ignored) {}
        }
    }

    synchronized void endSession(SessionShutdown target) throws Exception {
        Session current = onlineSession();
        if (current == null) throw new java.io.IOException("disconnected");
        target.execute(current);
        if (!stopped) events.state("ended");
        close();
    }

    boolean trustedBy(java.util.function.Function<String,String> pin) {
        return onlineSession() != null && verifiedFingerprint != null
                && verifiedFingerprint.equals(pin.apply(endpoint));
    }

    Session onlineSession() {
        Session current = session;
        return !stopped && input != null && current != null && current.isConnected() ? current : null;
    }

    void consumed() { if (window.availablePermits() < 12) window.release(); }

    private void setSize() {
        if (channel instanceof ChannelShell shell) shell.setPtySize(cols, rows, 0, 0);
        if (channel instanceof ChannelExec exec) exec.setPtySize(cols, rows, 0, 0);
    }

    private volatile int interval = 15000;

    void keepAlive(int seconds) {
        interval = switch (seconds) { case 0, 15, 30, 60 -> seconds * 1000; default -> 15000; };
        Session current = onlineSession();
        if (current != null) enqueue(() -> {
            try { current.setServerAliveInterval(interval); }
            catch (JSchException ignored) { /* Connection closed while applying settings. */ }
        });
    }

    void resize(int width, int height) {
        cols = Math.max(2, Math.min(width, 600));
        rows = Math.max(1, Math.min(height, 300));
        if (input != null) enqueue(this::setSize);
    }

    void send(byte[] bytes) { send(bytes,false); }

    void sendPassword(byte[] bytes) { send(bytes,true); }

    private void send(byte[] bytes, boolean sensitive) {
        if (input == null || stopped) {
            if(sensitive) Arrays.fill(bytes,(byte)0);
            return;
        }
        enqueue(() -> {
            try {
                input.write(bytes);
                input.flush();
            } catch (java.io.IOException failed) {
                if (!stopped) events.state("offline");
                close();
            } finally {
                if(sensitive) Arrays.fill(bytes,(byte)0);
            }
        });
    }

    private void enqueue(Runnable job) {
        try { writer.execute(job); }
        catch (java.util.concurrent.RejectedExecutionException full) {
            if (!stopped) {
                events.state("offline");
                new Thread(this::close).start();
            }
        }
    }

    @Override public void close() {
        stopped = true;
        window.release();
        writer.shutdownNow();
        Session s = session;
        if (s != null) s.disconnect();
    }
}
