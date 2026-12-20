package io.github.robotou.ssh;

import com.jcraft.jsch.*;
import java.io.*;
import java.nio.file.*;
import java.util.*;
import org.apache.sshd.server.SshServer;
import org.apache.sshd.server.channel.ChannelSession;
import org.apache.sshd.server.command.Command;
import org.apache.sshd.server.keyprovider.SimpleGeneratorHostKeyProvider;
import org.apache.sshd.server.shell.ProcessShellFactory;
import org.apache.sshd.server.subsystem.SubsystemFactory;
import org.junit.*;
import org.junit.rules.TemporaryFolder;
import static org.junit.Assert.*;
import static io.github.robotou.ssh.RemoteFiles.*;

public class RemoteFilesTest {
    @Rule public TemporaryFolder tmp=new TemporaryFolder();
    @Test public void filenamesAndPaths(){
        assertEquals("'/tmp/ab'\\'' cd'",quoted("/tmp/ab' cd"));
        for(String name:new String[]{"..",".","x/y","abc\r","a\nb","a\u001b[0m","a\u202eexe"," "})
            assertFalse(valid(name));
        assertThrows(IllegalArgumentException.class,()->quoted("/tmp/run\n"));
        assertEquals("/new",join("/","new"));
    }
    @Test public void savedOrderSurvivesNewKeys(){
        assertEquals(Arrays.asList("b","a","c"),KeyOrder.restore("a b c","b b removed a"));
        assertEquals(29,KeyOrder.restore(KeyOrder.KEYS,"").size());
    }
    static final String SFTP="/usr/lib/openssh/sftp-server";
    static void fixture(SshServer server,String home){
        server.setSubsystemFactories(Collections.singletonList(new SubsystemFactory(){
            public String getName(){return "sftp";}
            public Command createSubsystem(ChannelSession channel) throws IOException {
                return new ProcessShellFactory(SFTP,SFTP,"-d",home).createShell(channel);
            }
        }));
    }
    @Test public void realTransfers() throws Exception {
        Assume.assumeTrue(new File(SFTP).canExecute());
        String home=tmp.getRoot().getCanonicalPath();
        String pass=UUID.randomUUID().toString();
        try(SshServer server=SshServer.setUpDefaultServer()){
            server.setHost("127.0.0.1");server.setPort(0);
            server.setKeyPairProvider(new SimpleGeneratorHostKeyProvider());
            server.setPasswordAuthenticator((u,p,s)->u.equals("fixture")&&p.equals(pass));
            fixture(server,home);
            server.start();
            Session session=new JSch().getSession("fixture","127.0.0.1",server.getPort());
            session.setConfig("StrictHostKeyChecking","no");
            session.setPassword(pass);
            session.connect(8000);
            try(RemoteFiles files=new RemoteFiles(session)){
                files.connect();assertEquals(home,files.home());
                String dir=join(home,"? 目录*"),name="*? ' 图片\\ 1.png";
                files.mkdir(dir);
                String path=join(dir,name);
                byte[] expected=new byte[270001];new java.util.Random(0).nextBytes(expected);
                files.upload(dir,name,new ByteArrayInputStream(expected),n->{});
                assertEquals(1,files.list(dir).size());
                assertEquals(name,files.list(dir).get(0).name);
                assertThrows(FileAlreadyExistsException.class,()->files.upload(dir,name,new ByteArrayInputStream(new byte[0]),n->{}));
                assertThrows(IOException.class,()->files.upload(dir,"failed",new InputStream(){
                    public int read() throws IOException {throw new IOException();}
                },n->{}));
                assertEquals(1,files.list(dir).size());
                ByteArrayOutputStream copy=new ByteArrayOutputStream();
                files.download(path,copy,n->{});
                assertArrayEquals(expected,copy.toByteArray());
                assertThrows(SftpException.class,()->files.delete(dir,true));
                String next=join(dir,"renamed*");
                files.rename(path,next);
                assertEquals("renamed*",files.list(dir).get(0).name);
                files.delete(next,false);files.delete(dir,true);
                assertEquals(0,files.list(home).size());
            }finally{session.disconnect();}
        }
    }
}
