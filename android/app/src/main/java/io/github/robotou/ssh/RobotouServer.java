package io.github.robotou.ssh;

import com.jcraft.jsch.ChannelExec;
import com.jcraft.jsch.Session;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;

/** SSH control requests and PTY selection for the released robotou server. */
final class RobotouServer {
    interface Dialogs {
        InputStream approveInstall(String arch, String asset) throws IOException;
        String choose(List<Entry> entries, String fresh);
        void selected(String name);
        void installing();
    }

    static final class Entry {
        final String name;
        final int clients;
        Entry(String name, int clients) { this.name = name; this.clients = clients; }
    }

    static final class Failure extends Exception {
        final String state;
        Failure(String state) { super(state); this.state = state; }
    }

    // Do not evaluate paths or commands returned by the server. Only use fixed
    // commands, fixed release payloads and strictly validated terminal names.
    static final String FIND = """
            r="$HOME/.robotou/bin/robotou"
            if [ ! -x "$r" ]; then
              r=$(command -v robotou 2>/dev/null) || r=
              case "$r" in /*) ;; *) r= ;; esac
            fi
            """;
    static final String PROBE = FIND + """
            if [ -n "$r" ]; then
              "$r" server status >/dev/null 2>&1; status=$?
              case "$status" in 0) echo robotou:active;; 3) echo robotou:ready;; *) exit 93;; esac
            elif [ "$(uname -s)" = Linux ]; then
              case "$(uname -m)" in
                x86_64|amd64) echo robotou:x86_64;;
                aarch64|arm64) echo robotou:aarch64;;
                *) exit 94;;
              esac
            else exit 94; fi
            """;
    static final String LIST = FIND + "exec \"$r\" server list";
    static final String X86 = "665383a3b62adec42f10be8c0f3a2e96dbd4b54ec74fefa8b5959e73426fd325";
    static final String ARM = "b8df0e1208a32909423043d5ad4978449ed61fe3e744cd2b89385fbee0b20807";

    static String asset(String arch) {
        if (!arch.equals("x86_64") && !arch.equals("aarch64")) throw new IllegalArgumentException();
        return "robotou-" + arch + "-unknown-linux-musl.tar.gz";
    }

    static String install(String arch) {
        String file = asset(arch);
        String digest = arch.equals("x86_64") ? X86 : ARM;
        return """
                set -eu
                umask 077
                case "$HOME" in /*) ;; *) exit 95;; esac
                root="$HOME/.robotou"
                dir="$root/bin"
                [ ! -L "$root" ] && [ ! -L "$dir" ] || exit 95
                mkdir -p "$dir"
                cd "$dir"
                [ ! -e robotou ] && [ ! -L robotou ] || exit 95
                stage=$(mktemp -d .android-XXXXXXXX)
                trap 'rm -f "$stage/archive" "$stage/robotou"; rmdir "$stage"' EXIT
                cat > "$stage/archive"
                sum=$(sha256sum "$stage/archive")
                [ "${sum%% *}" = 'DIGEST' ] || exit 95
                tar -xOzf "$stage/archive" 'MEMBER/robotou' > "$stage/robotou"
                chmod 700 "$stage/robotou"
                "$stage/robotou" server status >/dev/null 2>&1 || [ "$?" = 3 ]
                ln -T "$stage/robotou" robotou
                echo robotou:installed
                """.replace("DIGEST", digest).replace("MEMBER", file.substring(0, file.length()-7));
    }

    static boolean valid(String name) {
        return name != null && name.matches("[A-Za-z0-9_][A-Za-z0-9_.:@+-]{0,511}");
    }

    static List<Entry> entries(String text) {
        List<Entry> result = new ArrayList<>();
        for (String line : text.split("\n")) {
            String[] fields = line.split("\t", 5);
            if (fields.length != 5 || !valid(fields[3]) || !fields[0].matches("[0-9]{1,8}")
                    || !fields[1].matches("[0-9]+")) continue;
            result.add(new Entry(fields[3], Integer.parseInt(fields[0])));
        }
        return result;
    }

    static String attach(String name, boolean existing) {
        if (!valid(name)) throw new IllegalArgumentException("session name");
        // v0.8.1 only uses --shell when creating a session. If it vanished
        // after the list request, an impossible path prevents a replacement.
        return FIND + "exec \"$r\" server attach '" + name + "'"
                + (existing ? " --shell /dev/null/robotou-resume-only" : "");
    }

    private final Session ssh;
    private final Dialogs dialogs;

    RobotouServer(Session ssh, Dialogs dialogs) { this.ssh = ssh; this.dialogs = dialogs; }

    String prepare(String id, String previous, boolean resume) throws Exception {
        if (!id.matches("[a-f0-9]{32}")) throw new Failure("missing");
        String probe = execute(PROBE, null);
        boolean live = probe.equals("robotou:active");
        if (!live && !probe.equals("robotou:ready")) {
            if (resume) throw new Failure("missing");
            if (!probe.equals("robotou:x86_64") && !probe.equals("robotou:aarch64"))
                throw new Failure("unsupported");
            String arch = probe.substring("robotou:".length());
            try (InputStream archive = dialogs.approveInstall(arch, asset(arch))) {
                if (archive == null) throw new Failure("cancelled");
                dialogs.installing();
                if (!execute(install(arch), archive).equals("robotou:installed"))
                    throw new Failure("installFailed");
            } catch (Failure e) { throw e; }
            catch (Exception e) { throw new Failure("installFailed"); }
        }
        List<Entry> entries = live ? entries(execute(LIST, null)) : new ArrayList<>();
        String fresh = "robotou-phone-" + id;
        String name = resume ? previous : entries.isEmpty() ? fresh : dialogs.choose(entries, fresh);
        if (name == null) throw new Failure("cancelled");
        boolean existing = resume || !name.equals(fresh);
        if (existing && entries.stream().noneMatch(e -> e.name.equals(name))) throw new Failure("missing");
        dialogs.selected(name);
        return attach(name, existing);
    }

    private String execute(String command, InputStream payload) throws Exception {
        return execute(ssh, command, payload, payload == null ? 20 : 240);
    }

    static String execute(Session ssh, String command, InputStream payload, int timeout) throws Exception {
        ChannelExec channel = (ChannelExec) ssh.openChannel("exec");
        ScheduledExecutorService timer = Executors.newSingleThreadScheduledExecutor();
        try {
            timer.schedule(channel::disconnect, timeout, TimeUnit.SECONDS);
            channel.setCommand(command);
            if (payload != null) channel.setInputStream(payload, true);
            InputStream from = channel.getInputStream();
            channel.connect(15000);
            ByteArrayOutputStream response = new ByteArrayOutputStream();
            byte[] buffer = new byte[4096];
            int n;
            while ((n = from.read(buffer)) >= 0) {
                if (response.size() + n > 256 * 1024) throw new Failure("probeFailed");
                response.write(buffer, 0, n);
            }
            for (int i=0; i<100 && !channel.isClosed() && channel.getExitStatus()<0; ++i)
                Thread.sleep(15);
            int status = channel.getExitStatus();
            if (status == 94) throw new Failure("unsupported");
            if (status != 0) throw new Failure(payload == null ? "probeFailed" : "installFailed");
            String responseText = new String(response.toByteArray(), StandardCharsets.UTF_8);
            return command.equals(LIST) ? responseText : responseText.trim();
        } finally {
            timer.shutdownNow();
            channel.disconnect();
        }
    }
}
