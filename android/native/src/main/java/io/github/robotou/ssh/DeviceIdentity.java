package io.github.robotou.ssh;

import com.jcraft.jsch.HostKey;
import com.jcraft.jsch.JSch;
import com.jcraft.jsch.KeyPair;
import com.jcraft.jsch.Session;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.util.Arrays;
import java.util.Base64;

/** One generated identity per profile. Only a public key travels over the exec channel. */
final class DeviceIdentity {
    static final String INSTALL = """
            set -eu
            umask 077
            case "$HOME" in /*) ;; *) exit 1;; esac
            cd "$HOME"
            [ ! -L .ssh ] || exit 1
            mkdir -p .ssh
            cd .ssh
            file=authorized_keys
            [ ! -L "$file" ] && { [ ! -e "$file" ] || [ -f "$file" ]; } || exit 1
            IFS=' ' read -r type blob comment
            [ "$type" = ecdsa-sha2-nistp256 ] && [ -n "$blob" ] || exit 1
            if [ -s "$file" ]; then
              found=$(awk -v key="$blob" '$1 !~ /^#/ {for(i=2;i<=NF;i++) if($i==key && $(i-1)=="ecdsa-sha2-nistp256") seen=1} END {print seen+0}' "$file")
              if [ "$found" = 1 ]; then echo present; exit 0; fi
              printf '\\n' >> "$file"
            fi
            printf '%s %s %s\\n' "$type" "$blob" "$comment" >> "$file"
            echo installed
            """;

    private static final class KeyBuffer extends ByteArrayOutputStream {
        void wipe(){Arrays.fill(buf,(byte)0);}
    }

    static byte[] generate() throws Exception {
        KeyPair key=KeyPair.genKeyPair(new JSch(),KeyPair.ECDSA,256);
        KeyBuffer encoded=new KeyBuffer();
        try {
            key.writePrivateKey(encoded);
            return encoded.toByteArray();
        } finally {
            encoded.wipe();
            key.dispose();
        }
    }

    static String fingerprint(byte[] key) throws Exception {
        byte[] digest=MessageDigest.getInstance("SHA-256").digest(key);
        return "SHA256:"+Base64.getEncoder().withoutPadding().encodeToString(digest);
    }

    static String installAndVerify(Session ssh,byte[] privateKey) throws Exception {
        KeyPair pair=KeyPair.load(new JSch(),privateKey,null);
        String fingerprint;
        try {
            fingerprint=fingerprint(pair.getPublicKeyBlob());
            ByteArrayOutputStream line=new ByteArrayOutputStream();
            pair.writePublicKey(line,"robotou-android");
            String result=RobotouServer.execute(ssh,INSTALL,new ByteArrayInputStream(line.toByteArray()),25);
            if(!result.equals("installed")&&!result.equals("present"))throw new java.io.IOException();
        } finally {pair.dispose();}

        // Verify with a separate login pinned to exactly the same host key. No shell or password.
        JSch client=new JSch();
        HostKey host=ssh.getHostKey();
        String known="target "+host.getType()+" "+host.getKey()+"\n";
        client.setKnownHosts(new ByteArrayInputStream(known.getBytes(StandardCharsets.US_ASCII)));
        Session verify=client.getSession(ssh.getUserName(),ssh.getHost(),ssh.getPort());
        try {
            client.addIdentity("device",privateKey,null,null);
            verify.setHostKeyAlias("target");
            verify.setConfig("StrictHostKeyChecking","yes");
            verify.setConfig("PreferredAuthentications","publickey");
            verify.connect(20000);
            return fingerprint;
        } finally {
            verify.disconnect();
            client.removeAllIdentity();
        }
    }
}
