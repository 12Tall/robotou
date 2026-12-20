package io.github.robotou.ssh;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.*;
import java.util.concurrent.*;
import java.util.concurrent.atomic.AtomicInteger;
import org.apache.sshd.server.SshServer;
import org.apache.sshd.server.keyprovider.SimpleGeneratorHostKeyProvider;
import org.apache.sshd.server.shell.ProcessShellFactory;
import org.junit.*;
import org.junit.rules.TemporaryFolder;
import static org.junit.Assert.*;

/** Opt in with ROBOTOU_TEST_AVD=emulator-PORT after installing both debug APKs. */
public class DeviceLoopTest {
    @Rule public TemporaryFolder tmp = new TemporaryFolder();

    @Test public void manualResume() throws Exception { exercise(false,false); }
    @Test public void automaticResume() throws Exception { exercise(true,false); }

    @Test public void sustainedOutput() throws Exception { exercise(true,true); }

    private String readText(Path file) throws IOException {
        return new String(Files.readAllBytes(file),java.nio.charset.StandardCharsets.UTF_8);
    }

    @Test public void deviceKeyLogin() throws Exception { exercise(false,false,true); }

    private void exercise(boolean automatic,boolean sustained) throws Exception {
        exercise(automatic,sustained,false);
    }

    private void exercise(boolean automatic,boolean sustained,boolean keyLogin) throws Exception {
        String serial=System.getenv("ROBOTOU_TEST_AVD");
        Assume.assumeTrue(serial!=null && serial.matches("emulator-[0-9]+"));
        Path dir=tmp.getRoot().toPath();
        Path task=dir.resolve("task");
        Files.write(task, """
                #!/bin/sh
                echo "test session $$"
                echo "$$" > "$HOME/pid"
                # util-linux script injects a Ctrl-D when the SSH pipe closes.
                # Keep the fixture shell alive across that single synthetic EOF.
                while read -r line || read -r line; do
                    case "$line" in
                        run) echo started; echo "$$" >> "$HOME/started"; sleep 7
                             echo "$$" > "$HOME/finished"; echo "finished $$";;
                        masked) stty -echo; printf 'test hidden input'; read -r answer; stty echo
                                if [ "$answer" = '中文42!' ]; then echo 'hidden input ok'; else echo 'unexpected input'; fi;;
                        check) echo "$$" > "$HOME/verified"; echo "connected $$";;
                        stream) n=0
                            while [ "$n" -lt 120 ]; do
                                awk 'BEGIN {for(i=0;i<300;i++)print "terminal-row",i,"abcdefghij"}'
                                n=$((n+1))
                                echo "tick-$n"
                                sleep 1
                            done
                            echo "stream-complete";;
                        cut) echo "$$" > "$HOME/cut";;
                    esac
                done
                """.getBytes(java.nio.charset.StandardCharsets.UTF_8));
        assertTrue(task.toFile().setExecutable(true,true));
        String home=dir.toString();
        SshServer server=SshServer.setUpDefaultServer();
        if(keyLogin && new java.io.File(RemoteFilesTest.SFTP).canExecute())
            RemoteFilesTest.fixture(server,home);
        server.setHost("127.0.0.1");
        server.setPort(0);
        server.setKeyPairProvider(new SimpleGeneratorHostKeyProvider());
        String pass=UUID.randomUUID().toString().replace("-","");
        Path authorized=dir.resolve(".ssh/authorized_keys");
        AtomicInteger installed=new AtomicInteger(),passwordLogins=new AtomicInteger();
        server.setPasswordAuthenticator((u,p,s)->{
            passwordLogins.incrementAndGet();
            return u.equals("android") && p.equals(pass);
        });
        server.setPublickeyAuthenticator((u,k,s)->{
            // Reject the initial verification. Retry must use the previously saved key.
            if(!keyLogin || installed.get()<2 || !u.equals("android"))return false;
            try{
                String entry=org.apache.sshd.common.config.keys.PublicKeyEntry.toString(k);
                return Files.readAllLines(authorized).contains(entry+" robotou-android");
            }catch(IOException missing){return false;}
        });
        AtomicInteger shutdowns=new AtomicInteger();
        AtomicInteger attaches=new AtomicInteger(),deployments=new AtomicInteger();
        server.setCommandFactory((channel,command)->{
            var match=java.util.regex.Pattern.compile("server attach '(robotou-phone-[a-f0-9]{32})'").matcher(command);
            boolean pty=match.find() && (command.equals(RobotouServer.attach(match.group(1),false)) ||
                command.equals(RobotouServer.attach(match.group(1),true)));
            var ending=java.util.regex.Pattern.compile("server kill '(robotou-phone-([a-f0-9]{32}))'").matcher(command);
            boolean kill=ending.find()&&command.equals(new SessionShutdown("robotou",ending.group(2),ending.group(1)).command());
            if(kill&&shutdowns.incrementAndGet()==1&&keyLogin)
                return new ProcessShellFactory("/bin/false","/bin/false").createShell(channel);
            boolean install=keyLogin && command.equals(DeviceIdentity.INSTALL);
            if(install)installed.incrementAndGet();
            if(command.equals(RobotouServer.install("x86_64")))deployments.incrementAndGet();
            if(!pty && !kill && !install && !command.equals(HostInfo.REPORT) && !command.equals(RobotouServer.PROBE) && !command.equals(RobotouServer.LIST)
                    && !command.equals(RobotouServer.install("x86_64")))throw new IOException("Unexpected command");
            List<String> args=new ArrayList<>(List.of("/usr/bin/env","-i","HOME="+home,
                "ROBOTOU_SERVER_DIR="+home+"/run","TERM=xterm-256color","SHELL=/bin/sh","PATH=/usr/bin:/bin"));
            if(pty){
                attaches.incrementAndGet();
                args.addAll(List.of("/usr/bin/script","-qefc",
                    "stty rows 24 cols 80; export SHELL=\"$HOME/task\"; "+command,"/dev/null"));
            }else args.addAll(List.of("/bin/sh","-c",command));
            return new ProcessShellFactory("env",args).createShell(channel);
        });
        SshServer second=SshServer.setUpDefaultServer();
        if(keyLogin){
            second.setHost("127.0.0.1");second.setPort(0);
            second.setKeyPairProvider(new SimpleGeneratorHostKeyProvider());
            second.setPasswordAuthenticator((user,p,session)->"android".equals(user)&&p.equals(pass));
            // A full-screen conversation that has no local scrollback. Only the
            // expected SGR wheel-up report can reveal the earlier message.
            second.setShellFactory(new ProcessShellFactory("/bin/bash","/bin/bash","-c","""
                printf '\\033[?1049h\\033[?1000h\\033[?1006h\\033[H[Allow]'
                IFS= read -r -d M press || exit 10
                IFS= read -r -d m release || exit 11
                [[ "$press" == $'\\033[<0;2;1' && "$press" == "$release" ]] || exit 12
                printf '\\033[HLatest message'
                IFS= read -r -d M wheel || exit 1
                [[ "$wheel" == $'\\033[<64;'* ]] || exit 2
                printf '\\033[?1000l\\033[?1006l\\033[2J\\033[HEarlier message'
                IFS= read -r -d '~' page || exit 3
                [[ "$page" == $'\\033[6' ]] || exit 4
                printf '\\033[?1049l\\033[H1. Allow once'
                IFS= read -r -n 1 digit || exit 13
                [[ "$digit" == 1 ]] || exit 14
                printf '\\033[Hother session [Y/n] '
                dd bs=1 count=1 of=/dev/null 2>/dev/null
                exit 0
                """));
            second.start();
        }
        Process probe=null;
        server.start();
        try {
            Path status=dir.resolve("status");
            probe=new ProcessBuilder("adb","-s",serial,"shell","am","instrument","-w","-r",
                "-e","port",Integer.toString(server.getPort()),"-e","testValue",pass,
                "-e","other",Integer.toString(second.getPort()),
                "-e","keyLogin",keyLogin?"yes":"no",
                "-e","sftp",new java.io.File(RemoteFilesTest.SFTP).canExecute()?"yes":"no",
                "-e","capture","yes".equals(System.getenv("ROBOTOU_CAPTURE_FIXTURE"))?"yes":"no",
                "-e","auto",automatic?"yes":"no","-e","stream",sustained?"yes":"no",
                "io.github.robotou.ssh.nativeui.test/io.github.robotou.ssh.NativeSmoke")
                .redirectErrorStream(true).redirectOutput(status.toFile()).start();
            int cuts=0;
            long limit=System.nanoTime()+TimeUnit.SECONDS.toNanos(sustained?300:120);
            while(probe.isAlive()&&System.nanoTime()<limit){
                if(automatic && cuts<2 && Files.exists(dir.resolve(cuts==0?"started":"cut"))){
                    Thread.sleep(500);
                    server.getActiveSessions().forEach(s->s.close(true));
                    cuts++;
                }
                Thread.sleep(100);
            }
            String result=readText(status);
            String stage=result.lines().filter(line->line.startsWith("INSTRUMENTATION_STATUS: stage="))
                .reduce((a,b)->b).orElse("no stage");
            assertFalse(stage,probe.isAlive());
            assertTrue(stage,result.contains("INSTRUMENTATION_RESULT: native=ok"));
            if(automatic)assertTrue(stage,result.contains("INSTRUMENTATION_RESULT: automatic="));
            String pid=readText(dir.resolve("pid"));
            assertEquals(pid,readText(dir.resolve("started")));
            assertEquals(pid,readText(dir.resolve("finished")));
            assertEquals(pid,readText(dir.resolve("verified")));
            if(keyLogin){
                if(new java.io.File(RemoteFilesTest.SFTP).canExecute())
                    assertArrayEquals(new byte[]{0,1,2,3,-1},Files.readAllBytes(dir.resolve("sample image.png")));
                assertEquals(3,installed.get());
                assertEquals(1,passwordLogins.get());
                assertEquals(1,Files.readAllLines(authorized).size());
                assertEquals("rw-------",java.nio.file.attribute.PosixFilePermissions.toString(Files.getPosixFilePermissions(authorized)));
            }
            assertEquals(automatic?0:keyLogin?2:1,shutdowns.get());
            if(!automatic){
                ProcessBuilder list=new ProcessBuilder(dir.resolve(".robotou/bin/robotou").toString(),"server","list");
                list.environment().put("HOME",home);list.environment().put("ROBOTOU_SERVER_DIR",home+"/run");
                Process live=list.start();
                assertTrue(live.waitFor(5,TimeUnit.SECONDS));
                assertEquals(0,live.exitValue());
                assertEquals("",new String(live.getInputStream().readAllBytes(),java.nio.charset.StandardCharsets.UTF_8).trim());
            }
            assertEquals(1,deployments.get());
            assertEquals(automatic?3:2,attaches.get());
            assertEquals(automatic?2:0,cuts);
        } finally {
            if(probe!=null && probe.isAlive())probe.destroy();
            if(keyLogin)second.stop(true);
            server.stop(true);
            Path robotou=dir.resolve(".robotou/bin/robotou");
            if(Files.isExecutable(robotou)){
                ProcessBuilder stop=new ProcessBuilder(robotou.toString(),"server","stop");
                stop.environment().put("ROBOTOU_SERVER_DIR",home+"/run");
                stop.environment().put("HOME",home);
                stop.start().waitFor(10,TimeUnit.SECONDS);
            }
        }
    }
}
