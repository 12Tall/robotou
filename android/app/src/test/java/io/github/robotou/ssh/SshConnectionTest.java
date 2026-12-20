package io.github.robotou.ssh;

import org.junit.Test;
import static org.junit.Assert.*;

public class SshConnectionTest {
    @Test public void endpointsAndPortsAreDistinct() {
        assertEquals("[example.test]:22", SshConnection.endpoint("Example.TEST", 22));
        assertEquals("[::1]:2200", SshConnection.endpoint("::1", 2200));
        for (String bad : new String[]{"", "-x", "host user", "me@host", "host\n"}) {
            assertThrows(IllegalArgumentException.class, () -> SshConnection.endpoint(bad, 22));
        }
        assertThrows(IllegalArgumentException.class, () -> SshConnection.endpoint("host", 65536));
    }

    @Test public void resumeOnlyAttachesToAnExactGeneratedName() {
        String id = "0123456789abcdef0123456789abcdef";
        String command = SshConnection.command(id, true);
        assertFalse(command.contains("new-session"));
        assertTrue(command.endsWith("attach-session -t =robotou-" + id));
        assertThrows(IllegalArgumentException.class, () -> SshConnection.command("a;ls", false));
    }
}
