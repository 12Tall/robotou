package io.github.robotou.ssh;

import java.io.ByteArrayInputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.BooleanSupplier;
import org.apache.sshd.server.SshServer;
import org.apache.sshd.server.keyprovider.SimpleGeneratorHostKeyProvider;
import org.apache.sshd.server.shell.ProcessShellFactory;
import org.junit.Assume;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;
import static org.junit.Assert.*;

public class NativeSessionTest {
    @Rule public TemporaryFolder tmp = new TemporaryFolder();
    final SshServer server = SshServer.setUpDefaultServer();
    final String password = UUID.randomUUID().toString();
    final String id = UUID.randomUUID().toString().replace("-", "");
    final String name = "robotou-phone-" + id;
    final AtomicInteger prompts = new AtomicInteger();
    static final File ARCHIVE = new File("../server-dist", RobotouServer.asset("x86_64"));

    private void start() throws Exception {
        Assume.assumeTrue(System.getProperty("os.name").equals("Linux")
                && System.getProperty("os.arch").equals("amd64") && new File("/usr/bin/script").canExecute());
        assertTrue("Run python3 prepare-servers.py", ARCHIVE.isFile());
        server.setHost("127.0.0.1");
        server.setPort(0);
        server.setKeyPairProvider(new SimpleGeneratorHostKeyProvider());
        server.setPasswordAuthenticator((u,p,s) -> u.equals("test") && p.equals(password));
        server.setPublickeyAuthenticator((u,k,s) -> false);
        server.setCommandFactory((channel, command) -> {
            boolean pty = command.equals(RobotouServer.attach(name, false))
                    || command.equals(RobotouServer.attach(name, true));
            if (!pty && !command.equals(RobotouServer.PROBE) && !command.equals(RobotouServer.LIST)
                    && !command.equals(RobotouServer.install("x86_64"))) throw new IOException("Unexpected request");
            String home = tmp.getRoot().toString();
            // A real SSH server sets the requested PTY geometry. A bare script
            // under Gradle otherwise starts with a 0x0 window and loses output.
            String[] shell = pty ? new String[]{"/usr/bin/script","-qefc",
                                         "stty rows 24 cols 80; "+command,"/dev/null"}
                                 : new String[]{"/bin/sh","-c",command};
            java.util.ArrayList<String> args = new java.util.ArrayList<>(java.util.Arrays.asList(
                    "/usr/bin/env","-i","HOME="+home,"ROBOTOU_SERVER_DIR="+home+"/run",
                    "TERM=xterm-256color","SHELL=/bin/sh","PATH=/usr/bin:/bin"));
            java.util.Collections.addAll(args,shell);
            return new ProcessShellFactory("env",args).createShell(channel);
        });
        server.start();
    }

    class Phone implements SshConnection.Events, RobotouServer.Dialogs, AutoCloseable {
        final SshConnection connection = new SshConnection("127.0.0.1",server.getPort(),"test",this);
        final StringBuffer text = new StringBuffer();
        final String answer;
        final Thread thread;
        volatile String state = "", chosen;
        volatile boolean sharing;
        Phone(String answer, boolean resume) {
            this.answer = answer;
            thread = new Thread(() -> connection.run(password.getBytes(StandardCharsets.UTF_8), null,
                    answer.equals("share") ? "11111111111111111111111111111111" : id, resume, this, resume ? name : null));
            thread.start();
        }
        public boolean trust(String host, String fingerprint) { return true; }
        public void state(String s) { state = s; }
        public void installing() { state = "installing"; }
        public void output(byte[] encoded) {
            text.append(new String(encoded, StandardCharsets.UTF_8));
            connection.consumed();
        }
        public InputStream approveInstall(String arch, String file) throws IOException {
            prompts.incrementAndGet();
            if (answer.equals("cancel")) return null;
            if (answer.equals("corrupt")) return new ByteArrayInputStream(new byte[]{1,2,3});
            return Files.newInputStream(ARCHIVE.toPath());
        }
        public void selected(String session) { chosen = session; }
        public String choose(List<RobotouServer.Entry> list, String fresh) {
            sharing = list.size()==1 && list.get(0).clients>0;
            return list.get(0).name;
        }
        void send(String s) { connection.send((s+"\r").getBytes(StandardCharsets.UTF_8)); }
        void await(BooleanSupplier condition) throws InterruptedException {
            for(int i=0; i<300 && !condition.getAsBoolean() && thread.isAlive(); i++) Thread.sleep(50);
            assertTrue("State: "+state,condition.getAsBoolean());
        }
        public void close() throws InterruptedException {
            connection.close();
            thread.join(4000);
            assertFalse(thread.isAlive());
        }
    }

    void stopServer(File exe) throws Exception {
        if (!exe.canExecute()) return;
        ProcessBuilder p = new ProcessBuilder(exe.toString(),"server","stop");
        p.environment().put("HOME",tmp.getRoot().toString());
        p.environment().put("ROBOTOU_SERVER_DIR",tmp.getRoot()+"/run");
        assertEquals(0,p.start().waitFor());
        // stop acknowledges the request before the server socket has closed.
        p.command(exe.toString(),"server","status");
        for (int i=0;i<100;i++) {
            if (p.start().waitFor()==3) return;
            Thread.sleep(50);
        }
        fail("Test server did not shut down");
    }

    @Test public void deployAndRecoverOriginalShell() throws Exception {
        start();
        File exe = new File(tmp.getRoot(),".robotou/bin/robotou");
        Path marker = new File(tmp.getRoot(),"result").toPath();
        try {
            try (Phone cancel = new Phone("cancel",false)) {
                cancel.await(()->cancel.state.equals("cancelled"));
                assertFalse(new File(tmp.getRoot(),".robotou").exists());
            }
            try (Phone invalid = new Phone("corrupt",false)) {
                invalid.await(()->invalid.state.equals("installFailed"));
                assertFalse(exe.exists());
            }
            try (Phone first = new Phone("install",false)) {
                first.await(()->first.text.length()>0);
                assertTrue(exe.canExecute());
                assertEquals(name, first.chosen);
                first.send("export RBT=retained; echo READY$RBT");
                first.await(()->first.text.indexOf("READYretained")>=0);
                try (Phone share = new Phone("share",false)) {
                    share.await(()->share.text.length()>0);
                    assertTrue(share.sharing);
                    assertEquals(name,share.chosen);
                    share.send("echo SHARED$RBT");
                    first.await(()->first.text.indexOf("SHAREDretained")>=0);
                }
                first.send("echo START$RBT; sleep 2; echo FINISHED$RBT; echo $$ >> \"$HOME/result\"");
                first.await(()->first.text.indexOf("STARTretained")>=0);
                assertFalse(Files.exists(marker));
                server.getActiveSessions().forEach(s->s.close(true));
                first.await(()->first.state.equals("offline"));
            }
            for(int i=0;i<80 && !Files.exists(marker);i++) Thread.sleep(100);
            String pid = new String(Files.readAllBytes(marker), StandardCharsets.UTF_8).trim();
            assertTrue(pid.matches("[0-9]+"));
            try (Phone resume = new Phone("resume",true)) {
                resume.await(()->resume.text.indexOf("FINISHEDretained")>=0);
                resume.send("echo RETURN$RBT-$$");
                resume.await(()->resume.text.indexOf("RETURNretained-"+pid)>=0);
            }
            stopServer(exe);
            try (Phone gone = new Phone("resume",true)) {
                gone.await(()->gone.state.equals("missing"));
            }
            assertEquals(3,prompts.get());
        } finally {
            server.stop(true);
            stopServer(exe);
        }
    }

    @Test public void listAndCommandOnlyAcceptRealSessionNames() {
        String rows="2\t123\tvim\trobotou-box-123\t/work\tfiles\n0\t123\tsh\tbad;name\t/tmp\n";
        assertEquals(1,RobotouServer.entries(rows).size());
        assertEquals(2,RobotouServer.entries(rows).get(0).clients);
        assertThrows(IllegalArgumentException.class,()->RobotouServer.attach("bad;name",true));
        assertThrows(IllegalArgumentException.class,()->RobotouServer.install("unsupported"));
        assertTrue(RobotouServer.attach(name,true).contains("--shell /dev/null/"));
    }
}
