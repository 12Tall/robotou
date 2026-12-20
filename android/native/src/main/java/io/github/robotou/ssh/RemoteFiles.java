package io.github.robotou.ssh;

import com.jcraft.jsch.*;
import java.io.*;
import java.util.*;
import java.util.function.LongConsumer;

/** One independent SFTP channel per operation, on the already verified transport. */
final class RemoteFiles implements AutoCloseable {
    static final class Entry {
        final String name;
        final boolean dir,regular;
        final long size;
        Entry(String name,SftpATTRS attrs){
            this.name=name;dir=attrs.isDir();regular=attrs.isReg();size=attrs.getSize();
        }
    }
    private final ChannelSftp channel;
    RemoteFiles(Session session) throws JSchException {
        channel=(ChannelSftp)session.openChannel("sftp");
    }
    void connect() throws JSchException {channel.connect(10000);}
    public void close(){channel.disconnect();}
    static boolean unsafe(String value){
        return value.codePoints().anyMatch(c->Character.isISOControl(c)||Character.getType(c)==Character.FORMAT
                ||c==0x2028||c==0x2029||c==0xfffd);
    }
    static boolean valid(String name){
        return !name.trim().isEmpty()&&!name.equals(".")&&!name.equals("..")&&!name.contains("/")&&!unsafe(name);
    }
    static String join(String dir,String name){
        if(!valid(name)||!dir.startsWith("/")||unsafe(dir))throw new IllegalArgumentException();
        return dir+(dir.endsWith("/")?"":"/")+name;
    }
    static String quoted(String path){
        if(!path.startsWith("/")||unsafe(path))throw new IllegalArgumentException();
        return "'"+path.replace("'","'\\''")+"'";
    }
    // JSch interprets globs even for single-object calls. mkdir takes a raw path.
    private static String literal(String path){
        return path.replace("\\","\\\\").replace("*","\\*").replace("?","\\?");
    }
    String home() throws SftpException {
        String home=channel.pwd();
        if(!home.startsWith("/")||unsafe(home))throw new IllegalArgumentException();
        return home;
    }
    boolean truncated;
    List<Entry> list(String path) throws SftpException {
        List<Entry> entries=new ArrayList<>();
        channel.ls(literal(path),entry->{
            if(entries.size()>=5000){truncated=true;return ChannelSftp.LsEntrySelector.BREAK;}
            if(valid(entry.getFilename()))entries.add(new Entry(entry.getFilename(),entry.getAttrs()));
            return ChannelSftp.LsEntrySelector.CONTINUE;
        });
        entries.sort(Comparator.comparing((Entry e)->!e.dir).thenComparing(e->e.name,String.CASE_INSENSITIVE_ORDER));
        return entries;
    }
    private void requireNew(String path) throws SftpException,IOException {
        try{channel.lstat(literal(path));}
        catch(SftpException missing){
            if(missing.id==ChannelSftp.SSH_FX_NO_SUCH_FILE)return;
            throw missing;
        }
        throw new java.nio.file.FileAlreadyExistsException(path);
    }
    void mkdir(String path) throws SftpException {channel.mkdir(path);}
    void rename(String old,String target) throws Exception {
        requireNew(target);
        channel.rename(literal(old),literal(target));
    }
    void delete(String path,boolean dir) throws SftpException {
        if(dir)channel.rmdir(literal(path));else channel.rm(literal(path));
    }
    private long copy(InputStream in,OutputStream out,LongConsumer progress) throws IOException {
        long total=0;
        byte[] block=new byte[65536];
        int n;
        while((n=in.read(block))!=-1){
            if(Thread.currentThread().isInterrupted())throw new InterruptedIOException();
            out.write(block,0,n);total+=n;progress.accept(total);
        }
        return total;
    }
    void upload(String dir,String name,InputStream in,LongConsumer progress) throws Exception {
        String target=join(dir,name),tmp=join(dir,".robotou-"+UUID.randomUUID()+".part");
        requireNew(target);
        boolean cleanup=false;
        try{
            long count;
            try(OutputStream out=channel.put(literal(tmp))){
                cleanup=true;
                count=copy(in,out,progress);
            }
            if(channel.lstat(literal(tmp)).getSize()!=count||Thread.currentThread().isInterrupted())throw new IOException();
            if(channel.getExtension("hardlink@openssh.com")!=null){
                channel.hardlink(literal(tmp),literal(target));
            }else{
                rename(tmp,target);
                cleanup=false;
            }
        }finally{
            if(cleanup)try{channel.rm(literal(tmp));}catch(SftpException ignored){}
        }
    }
    void download(String path,OutputStream out,LongConsumer progress) throws Exception {
        String src=literal(path);
        SftpATTRS attrs=channel.lstat(src);
        if(!attrs.isReg())throw new IOException();
        try(InputStream in=channel.get(src)){
            if(copy(in,out,progress)!=attrs.getSize())throw new IOException();
        }
    }
}
