package io.github.robotou.ssh;

import java.io.File;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Base64;
import java.util.UUID;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.BooleanSupplier;
import org.apache.sshd.server.SshServer;
import org.apache.sshd.server.keyprovider.SimpleGeneratorHostKeyProvider;
import org.apache.sshd.server.shell.ProcessShellFactory;
import org.junit.Assume;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;
import static org.junit.Assert.*;

/** Only the two expected tmux commands are accepted by the loopback fixture. */
public class ResumeTest {
    @Rule public TemporaryFolder temp = new TemporaryFolder();
    final String id = UUID.randomUUID().toString().replace("-", "");
    String socket() { return new File(temp.getRoot(), "tmux.sock").getAbsolutePath(); }
    final String password = UUID.randomUUID().toString();
    final AtomicReference<String> pin = new AtomicReference<>();
    final SshServer server = SshServer.setUpDefaultServer();

    class Client implements AutoCloseable, SshConnection.Events {
        final SshConnection ssh = new SshConnection("127.0.0.1", server.getPort(), "test", this);
        final StringBuffer output = new StringBuffer();
        volatile String state = "";
        final Thread worker;
        Client(boolean resume) { this(resume, null); }
        Client(boolean resume, byte[] key) {
            byte[] secret = key == null ? password.getBytes(StandardCharsets.UTF_8) : new byte[0];
            worker = new Thread(() -> ssh.run(secret, key, id, resume));
            worker.start();
        }
        public boolean trust(String endpoint, String key) {
            pin.compareAndSet(null, key);
            return pin.get().equals(key);
        }
        public void state(String status) { state = status; }
        public void output(byte[] data) {
            output.append(new String(data, StandardCharsets.UTF_8));
            ssh.consumed();
        }
        void await(BooleanSupplier test) throws Exception {
            for (int i = 0; i < 150 && !test.getAsBoolean(); i++) Thread.sleep(50);
            assertTrue(state + " " + output, test.getAsBoolean());
        }
        public void close() throws Exception {
            ssh.close();
            worker.join(3000);
            assertFalse(worker.isAlive());
        }
    }

    String pane() throws Exception {
        Process p = new ProcessBuilder("tmux", "-S", socket(), "list-panes", "-t", "robotou-" + id,
                "-F", "#{pane_pid}").start();
        String pid = new String(p.getInputStream().readAllBytes(), StandardCharsets.UTF_8).trim();
        p.waitFor();
        return pid;
    }

    @Test public void reconnectToSameShellAfterTransportLoss() throws Exception {
        Assume.assumeTrue(new File("/usr/bin/tmux").canExecute() && new File("/usr/bin/script").canExecute());
        Path marker = temp.getRoot().toPath().resolve("finished");
        server.setHost("127.0.0.1");
        server.setPort(0);
        server.setKeyPairProvider(new SimpleGeneratorHostKeyProvider());
        server.setPasswordAuthenticator((u, p, s) -> u.equals("test") && p.equals(password));
        java.security.KeyPairGenerator generator = java.security.KeyPairGenerator.getInstance("RSA");
        generator.initialize(2048);
        java.security.KeyPair identity = generator.generateKeyPair();
        server.setPublickeyAuthenticator((u, key, session) -> u.equals("test") && identity.getPublic().equals(key));
        String pem = "-----BEGIN PRIVATE KEY-----\n" +
                Base64.getMimeEncoder().encodeToString(identity.getPrivate().getEncoded()) +
                "\n-----END PRIVATE KEY-----\n";
        server.setCommandFactory((channel, command) -> {
            if (!command.equals(SshConnection.command(id, true)) && !command.equals(SshConnection.command(id, false)))
                throw new IOException("unexpected test command");
            String isolated = command.replace("tmux ", "tmux -S \"$HOME/tmux.sock\" -f /dev/null ");
            return new ProcessShellFactory("env", "/usr/bin/env", "TERM=xterm-256color", "SHELL=/bin/sh",
                    "HOME=" + temp.getRoot(), "/usr/bin/script", "-qefc", isolated, "/dev/null").createShell(channel);
        });
        try {
            server.start();
            String pid;
            try (Client a = new Client(false)) {
                a.await(() -> a.output.length() > 0);
                a.ssh.resize(80, 30);
                pid = pane();
                assertFalse(pid.isEmpty());
                String task = "export RBT=retained; echo BEGIN$RBT; sleep 2; echo done >> \"$HOME/finished\"\r";
                a.ssh.send(task.getBytes(StandardCharsets.UTF_8));
                a.await(() -> a.output.indexOf("BEGINretained") >= 0);
                assertFalse(Files.exists(marker));
                server.getActiveSessions().forEach(session -> session.close(true));
                a.await(() -> a.state.equals("offline"));
                a.await(() -> Files.exists(marker));
            }
            try (Client b = new Client(true, pem.getBytes(StandardCharsets.US_ASCII))) {
                b.await(() -> b.output.length() > 0);
                assertEquals(pid, pane());
                b.ssh.send("echo AFTER$RBT\r".getBytes(StandardCharsets.UTF_8));
                b.await(() -> b.output.indexOf("AFTERretained") >= 0);
                assertEquals("done\n", new String(Files.readAllBytes(marker), StandardCharsets.UTF_8));
            }
            new ProcessBuilder("tmux", "-S", socket(), "kill-server").start().waitFor();
            try (Client gone = new Client(true)) {
                gone.await(() -> gone.state.equals("missing"));
                assertEquals("", pane());
            }
            pin.set("unexpected");
            try (Client refused = new Client(false)) {
                refused.await(() -> refused.state.equals("untrusted"));
                assertEquals("", pane());
            }
        } finally {
            server.stop(true);
            new ProcessBuilder("tmux", "-S", socket(), "kill-server").start().waitFor();
        }
    }
}
