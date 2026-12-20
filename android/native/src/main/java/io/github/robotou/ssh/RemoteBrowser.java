package io.github.robotou.ssh;

import android.app.*;
import android.content.*;
import android.database.Cursor;
import android.net.Uri;
import android.os.*;
import android.provider.OpenableColumns;
import android.text.format.Formatter;
import android.view.*;
import android.widget.*;
import java.io.*;
import java.util.*;
import static io.github.robotou.ssh.NativeActivity.*;
import static io.github.robotou.ssh.RemoteFiles.*;

final class RemoteBrowser {
    private final NativeActivity a;
    private final Tab tab;
    private final SshConnection ssh;
    private final AlertDialog dialog;
    private final TextView path,status;
    private final ListView list;
    private final Button up,upload,mkdir,refresh;
    private String dir,download;
    private Uri clip;
    private int picker;
    private List<Entry> entries=Collections.emptyList();
    private final Handler main=new Handler(Looper.getMainLooper());
    private volatile Thread worker;
    private volatile RemoteFiles channel;
    private long lastUpdate;
    private final Runnable timeout=this::timedOut;
    private void timedOut(){if(worker!=null){close();a.toast(a.t("传输超时","Transfer timed out"));}}

    RemoteBrowser(NativeActivity a,Tab tab,SshConnection ssh,Uri clip){
        this.a=a;this.tab=tab;this.ssh=ssh;this.clip=clip;
        LinearLayout body=a.box(false),bar=a.box(true);
        body.addView(a.text(address(tab.host),14,GREEN));
        path=a.text("",15,INK);path.setMaxLines(4);body.addView(path);
        up=a.button("↑",()->load(dir.substring(0,Math.max(1,dir.lastIndexOf('/')))));
        up.setContentDescription(a.t("上级目录","Parent"));
        refresh=a.button("↻",()->load(dir));refresh.setContentDescription(a.t("刷新","Refresh"));
        mkdir=a.button(a.t("新建","New"),this::mkdir);
        upload=a.button(clip==null?a.t("上传","Upload"):a.t("传到这里","Send here"),this::choose);
        for(Button b:new Button[]{up,refresh,mkdir,upload}){b.setPadding(a.dp(3),0,a.dp(3),0);bar.addView(b);}
        body.addView(bar);
        status=a.text("",13,MUTE);status.setMaxLines(4);body.addView(status);
        list=new ListView(a);body.addView(list,new LinearLayout.LayoutParams(-1,a.dp(320)));
        list.setOnItemClickListener((p,v,i,id)->{if(ready()){
            Entry e=entries.get(i);
            if(e.dir)load(join(dir,e.name));else actions(e);
        }});
        list.setOnItemLongClickListener((p,v,i,id)->{if(ready())actions(entries.get(i));return true;});
        dialog=new AlertDialog.Builder(a).setTitle(clip==null?a.t("远程文件","Remote files"):a.t("选择上传目录","Choose destination"))
                .setView(body).setNegativeButton(android.R.string.cancel,null).show();
        dialog.setOnDismissListener(d->cancel());
        dialog.setOnKeyListener((d,key,event)->{
            if(event.getAction()!=KeyEvent.ACTION_DOWN||event.getRepeatCount()!=0)return false;
            if(key==KeyEvent.KEYCODE_ESCAPE){close();return true;}
            if(!ready())return false;
            int i=list.getSelectedItemPosition();
            if(key==KeyEvent.KEYCODE_F5)load(dir);
            else if(key==KeyEvent.KEYCODE_N)mkdir();
            else if(i>=0&&key==KeyEvent.KEYCODE_F2)rename(entries.get(i));
            else if(i>=0&&key==KeyEvent.KEYCODE_FORWARD_DEL)delete(entries.get(i));
            else return false;
            return true;
        });
        load(tab.directory);
    }
    private boolean validSession(){return dialog.isShowing()&&a.matches(tab,ssh);}
    private boolean ready(){return validSession()&&worker==null&&picker==0&&dir!=null;}
    void close(){dialog.dismiss();cancel();}
    private void cancel(){
        main.removeCallbacks(timeout);
        Thread thread=worker;worker=null;
        if(thread!=null)thread.interrupt();
        RemoteFiles f=channel;
        if(f!=null)new Thread(f::close,"sftp-close").start();
    }
    private void controls(boolean enabled){
        up.setEnabled(enabled&&dir!=null&&!"/".equals(dir));
        refresh.setEnabled(enabled);
        upload.setEnabled(enabled&&dir!=null);
        mkdir.setEnabled(enabled&&dir!=null);
        list.setEnabled(enabled&&dir!=null);
    }
    private void progress(long bytes){
        long now=SystemClock.elapsedRealtime();
        if(now-lastUpdate<250)return;
        lastUpdate=now;
        Thread current=Thread.currentThread();
        main.post(()->{
            if(current!=worker)return;
            main.removeCallbacks(timeout);main.postDelayed(timeout,60000);
            status.setText(Formatter.formatFileSize(a,bytes));
        });
    }
    private interface Task {Runnable run(RemoteFiles files) throws Exception;}
    private void run(Task task){
        if(!validSession()||worker!=null||picker!=0)return;
        controls(false);status.setText(a.t("处理中…","Working…"));
        main.postDelayed(timeout,60000);
        worker=new Thread(()->{
            Thread current=Thread.currentThread();
            Runnable success=null;
            String error=a.t("操作失败，请检查 SFTP、权限和路径","Check SFTP, permissions and path");
            try(RemoteFiles files=new RemoteFiles(ssh.onlineSession())){
                channel=files;
                if(current!=worker)return;
                files.connect();
                if(current!=worker||!a.trusted(ssh))return;
                success=task.run(files);
            }catch(java.nio.file.FileAlreadyExistsException exists){
                error=a.t("名称已存在，请换一个名称","Name already exists. Choose another.");
            }catch(Exception ignored){
                // Remote errors and local URIs stay private.
            }finally{
                channel=null;
                Runnable done=success;String failure=error;
                main.post(()->{
                    if(current!=worker)return;
                    main.removeCallbacks(timeout);worker=null;
                    if(!validSession()){close();return;}
                    controls(true);
                    if(done!=null)done.run();
                    else{
                        if(dir==null)tab.directory="";
                        status.setText(failure);
                    }
                });
            }
        },"sftp");
        worker.start();
    }
    private void load(String target){
        run(f->{
            String next=target==null||target.isEmpty()?f.home():target;
            List<Entry> result=f.list(next);
            return ()->{
                dir=tab.directory=next;path.setText(next);entries=result;
                List<String> rows=new ArrayList<>();
                for(Entry e:entries)rows.add((e.dir?"▸  ":e.regular?"":"↗  ")+e.name+
                        (e.regular?"   ·   "+Formatter.formatFileSize(a,e.size):""));
                list.setAdapter(new ArrayAdapter<>(a,android.R.layout.simple_list_item_1,rows));
                controls(true);
                status.setText(clip!=null?a.t("选好目录后点「传到这里」","Tap Send here after choosing a folder"):
                    f.truncated?a.t("仅显示前 5000 项","First 5000 items only"):
                    rows.isEmpty()?a.t("空目录，可新建或上传","Empty folder. Create or upload a file."):
                    a.t("长按管理文件或目录","Hold an item for actions"));
            };
        });
    }
    private void mkdir(){
        if(!ready())return;
        a.prompt(a.t("新建目录","New folder"),a.t("名称","Name"),"",value->{
            if(!valid(value))return false;
            run(f->{f.mkdir(join(dir,value));return ()->load(dir);});return true;
        });
    }
    private void actions(Entry e){
        String rename=a.t("重命名","Rename"),remove=a.t("删除","Delete"),paste=a.t("粘贴路径","Paste path");
        String name=join(dir,e.name);
        if(e.regular)a.menu(e.name,new String[]{a.t("下载","Download"),paste,rename,remove},
                ()->pick(e.name),()->paste(name),()->rename(e),()->delete(e));
        else a.menu(e.name,new String[]{paste,rename,remove},()->paste(name),()->rename(e),()->delete(e));
    }
    private void rename(Entry e){
        a.prompt(a.t("重命名","Rename"),a.t("名称","Name"),e.name,value->{
            if(!valid(value))return false;
            if(!value.equals(e.name))run(f->{f.rename(join(dir,e.name),join(dir,value));return ()->load(dir);});
            return true;
        });
    }
    private void delete(Entry e){
        String full=join(dir,e.name);
        a.ask(a.t("删除远程项目？","Delete remote item?"),address(tab.host)+"\n"+full+"\n"+
                a.t("只可删除文件或空目录，无法撤销。","Only files or empty folders. Cannot be undone."),
                ()->run(f->{f.delete(full,e.dir);return ()->load(dir);}));
    }
    private void paste(String full){
        if(!validSession())return;
        close();tab.buffer.paste(quoted(full));a.pane.requestFocus();
    }
    private void choose(){
        if(!ready())return;
        if(clip==null)pick(null);else prepare(clip);
    }
    private void pick(String name){
        if(!ready())return;
        download=name;
        Intent intent=new Intent(name==null?Intent.ACTION_OPEN_DOCUMENT:Intent.ACTION_CREATE_DOCUMENT)
                .setType(name==null?"*/*":"application/octet-stream").addCategory(Intent.CATEGORY_OPENABLE);
        if(name!=null)intent.putExtra(Intent.EXTRA_TITLE,name);
        picker=a.nextDocumentRequest();
        try{a.startActivityForResult(intent,picker);}
        catch(ActivityNotFoundException unavailable){picker=0;a.toast(a.t("找不到文件选择器","Document picker unavailable"));}
    }
    void result(int request,int result,Intent data){
        if(request!=picker||picker==0)return;
        picker=0;
        if(!ready()||result!=Activity.RESULT_OK||data==null)return;
        Uri uri=data.getData();
        if(uri==null||!"content".equals(uri.getScheme()))return;
        if(download==null){prepare(uri);return;}
        String full=join(dir,download);
        run(f->{
            try(OutputStream out=a.getContentResolver().openOutputStream(uri,"wt")){
                f.download(full,out,this::progress);
            }
            return ()->status.setText(a.t("下载完成","Downloaded"));
        });
    }
    private void prepare(Uri uri){
        if(!ready())return;
        String destination=dir;
        controls(false);main.postDelayed(timeout,30000);
        worker=new Thread(()->{
            Thread current=Thread.currentThread();
            String name=null;
            try(Cursor c=a.getContentResolver().query(uri,new String[]{OpenableColumns.DISPLAY_NAME},null,null,null)){
                if(c!=null&&c.moveToFirst())name=c.getString(0);
            }catch(RuntimeException ignored){}
            String initial=name!=null&&valid(name)?name:"upload-"+System.currentTimeMillis();
            main.post(()->{
                if(current!=worker||!validSession())return;
                main.removeCallbacks(timeout);worker=null;controls(true);
                a.prompt(a.t("上传到 ","Upload to ")+destination,a.t("文件名","Filename"),initial,value->{
                    if(!valid(value))return false;
                    run(f->{
                        try(InputStream in=a.getContentResolver().openInputStream(uri)){
                            f.upload(destination,value,in,this::progress);
                        }
                        return ()->uploaded(join(destination,value));
                    });
                    return true;
                });
            });
        },"file-name");
        worker.start();
    }
    private void uploaded(String full){
        clip=null;upload.setText(a.t("上传","Upload"));dialog.setTitle(a.t("远程文件","Remote files"));
        load(dir);
        new AlertDialog.Builder(a).setTitle(a.t("上传完成","Uploaded")).setMessage(address(tab.host)+"\n"+full)
                .setNegativeButton(android.R.string.cancel,null)
                .setPositiveButton(a.t("粘贴路径","Paste path"),(d,w)->paste(full)).show();
    }
}
