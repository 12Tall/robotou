package io.github.robotou.ssh;

import java.io.IOException;
import java.io.File;
import org.junit.*;
import org.junit.rules.TemporaryFolder;
import static org.junit.Assert.*;

public class SessionShutdownTest {
    @Rule public TemporaryFolder dir=new TemporaryFolder();
    static final String ID="12345678901234567890123456789012";

    @Test public void exactRemoteIdentity() throws Exception {
        SessionShutdown target=new SessionShutdown("robotou",ID,"desktop-1");
        assertTrue(target.command().endsWith("server kill 'desktop-1'"));
        assertFalse(target.command().contains("server stop"));
        assertTrue(target.present("1\t23\tsh\tdesktop-1\t/tmp\n"));
        assertFalse(target.present("1\t23\tsh\tdesktop-10\t/tmp\n"));
        assertThrows(IOException.class,()->target.present("unexpected response"));
        for(String name:new String[]{"","--all","bad'","x\n","$(x)","name; exit"})
            assertThrows(IllegalArgumentException.class,()->new SessionShutdown("robotou",ID,name));
        assertThrows(IllegalArgumentException.class,()->new SessionShutdown("tmux","bad id",""));
        assertThrows(IllegalArgumentException.class,()->new SessionShutdown("plain",ID,""));
    }
    private int tmux(String command) throws Exception {
        ProcessBuilder proc=new ProcessBuilder("/bin/sh","-c",command);
        proc.environment().clear();
        proc.environment().put("PATH","/usr/bin:/bin");
        proc.environment().put("HOME",dir.getRoot().getAbsolutePath());
        proc.environment().put("TMUX_TMPDIR",dir.getRoot().getAbsolutePath());
        return proc.start().waitFor();
    }
    @Test public void tmuxKeepsOtherSessions() throws Exception {
        Assume.assumeTrue(new File("/usr/bin/tmux").canExecute());
        SessionShutdown target=new SessionShutdown("tmux",ID,"not-a-target");
        String name="robotou-"+ID;
        assertEquals(0,tmux("tmux -f /dev/null new-session -d -s "+name+" 'sleep 30'"));
        try{
            assertEquals(0,tmux("tmux new-session -d -s "+name+"other 'sleep 30'"));
            assertEquals(0,tmux(target.command()));
            assertNotEquals(0,tmux("tmux has-session -t ="+name));
            assertNotEquals(0,tmux(target.command()));
            assertEquals(0,tmux("tmux has-session -t ="+name+"other"));
        }finally{
            tmux("tmux kill-session -t ="+name+"other");
            tmux("tmux kill-session -t ="+name);
        }
    }
}
