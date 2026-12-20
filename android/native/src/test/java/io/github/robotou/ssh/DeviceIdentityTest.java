package io.github.robotou.ssh;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import org.junit.Assume;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;
import static org.junit.Assert.*;

public class DeviceIdentityTest {
    @Rule public TemporaryFolder tmp=new TemporaryFolder();
    private static final String TEST_LINE="ecdsa-sha2-nistp256 test-blob robotou-android\n";

    private int install(Path home) throws Exception {
        ProcessBuilder shell=new ProcessBuilder("/bin/sh","-c",DeviceIdentity.INSTALL);
        shell.environment().put("HOME",home.toString());
        Process p=shell.start();
        try(var stream=p.getOutputStream()){stream.write(TEST_LINE.getBytes(StandardCharsets.US_ASCII));}
        return p.waitFor();
    }

    @Test public void keepsExistingEntriesAndRespectsRestrictedKeys() throws Exception {
        Assume.assumeTrue(System.getProperty("os.name").equals("Linux"));
        Path home=tmp.getRoot().toPath(), keys=Files.createDirectory(home.resolve(".ssh")).resolve("authorized_keys");
        String other="ssh-ed25519 different old";
        Files.write(keys,other.getBytes(StandardCharsets.US_ASCII));
        assertEquals(0,install(home));
        assertEquals(0,install(home));
        assertEquals(other+"\n"+TEST_LINE,new String(Files.readAllBytes(keys),StandardCharsets.US_ASCII));
        String restricted="command=\"run a task\",restrict "+TEST_LINE;
        Files.write(keys,restricted.getBytes(StandardCharsets.US_ASCII));
        assertEquals(0,install(home));
        assertEquals(restricted,new String(Files.readAllBytes(keys),StandardCharsets.US_ASCII));
    }

    @Test public void refusesLinkedPaths() throws Exception {
        Assume.assumeTrue(System.getProperty("os.name").equals("Linux"));
        Path home=tmp.getRoot().toPath(), dir=Files.createDirectory(home.resolve(".ssh"));
        Path file=Files.createFile(home.resolve("other"));
        Files.createSymbolicLink(dir.resolve("authorized_keys"),file);
        assertNotEquals(0,install(home));
        assertEquals(0,Files.size(file));
        Path second=Files.createDirectory(home.resolve("second"));
        Files.createSymbolicLink(second.resolve(".ssh"),dir);
        assertNotEquals(0,install(second));
    }
}
