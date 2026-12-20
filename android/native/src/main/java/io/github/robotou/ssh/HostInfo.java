package io.github.robotou.ssh;

import android.app.AlertDialog;
import android.os.SystemClock;
import android.view.KeyEvent;
import android.widget.*;
import java.text.DateFormat;
import java.util.Date;
import static io.github.robotou.ssh.NativeActivity.*;

final class HostInfo {
    // No terminal input or user-supplied command fragments.
    static final String REPORT="""
        export LC_ALL=C
        printf 'host=%s\\n' "$(uname -n)"
        printf 'os=%s\\n' "$(uname -srm)"
        awk '{print "load=" $1 "  " $2 "  " $3}' /proc/loadavg 2>/dev/null
        awk '{print "up=" int($1/60)}' /proc/uptime 2>/dev/null
        awk '/^MemTotal:/{t=$2} /^MemAvailable:/{a=$2} END{if(t && a)print "mem=" int((t-a)/1024) " / " int(t/1024) " MiB"}' /proc/meminfo 2>/dev/null
        df -Pk "$HOME" 2>/dev/null | awk 'NR==2{print "disk=" $5}'
        """;
    private final NativeActivity a;
    private final Tab tab;
    private final SshConnection ssh;
    private final TextView stats;
    private final AlertDialog dialog;
    private final Button refresh;

    HostInfo(NativeActivity a,Tab tab,SshConnection ssh,Runnable edit){
        this.a=a;this.tab=tab;this.ssh=ssh;
        ScrollView scroll=new ScrollView(a);
        LinearLayout box=a.box(false);scroll.addView(box);
        int interval=tab.host.optInt("keepAlive",15);
        box.addView(a.text(address(tab.host),16,GREEN));
        box.addView(a.text(tab.mode+"   ·   "+a.t("保活 ","Keepalive ")+(interval==0?a.t("关闭","Off"):interval+" s × 3"),14,MUTE));
        stats=a.text("",15,INK);stats.setMaxLines(40);box.addView(stats);
        dialog=new AlertDialog.Builder(a).setTitle(tab.label()).setView(scroll)
            .setNeutralButton(a.t("编辑主机","Edit host"),(d,w)->edit.run())
            .setNegativeButton(android.R.string.cancel,null).setPositiveButton(a.t("刷新","Refresh"),null).show();
        refresh=dialog.getButton(AlertDialog.BUTTON_POSITIVE);
        refresh.setOnClickListener(v->load());
        dialog.setOnKeyListener((d,code,event)->{
            if(code==KeyEvent.KEYCODE_ESCAPE){dialog.dismiss();return true;}
            if(code!=KeyEvent.KEYCODE_F5)return false;
            if(event.getAction()==KeyEvent.ACTION_DOWN&&refresh.isEnabled())load();
            return true;
        });
        load();
    }
    private void load(){
        if(!a.matches(tab,ssh)){stats.setText(a.t("连接不可用","Connection unavailable"));return;}
        refresh.setEnabled(false);
        stats.setText(a.t("正在读取…","Loading…"));
        new Thread(()->{
            String report="";
            try{report=RobotouServer.execute(ssh.onlineSession(),REPORT,null,8);}
            catch(Exception ignored){}
            String data=report;
            a.runOnUiThread(()->{
                if(!dialog.isShowing())return;
                if(!a.matches(tab,ssh)){dialog.dismiss();return;}
                refresh.setEnabled(true);
                StringBuilder out=new StringBuilder(a.t("已连接 ","Connected ")).append((SystemClock.elapsedRealtime()-tab.since)/1000).append(" s\n");
                for(String line:data.split("\n")){
                    int split=line.indexOf('=');
                    if(split<=0||line.length()>140||RemoteFiles.unsafe(line))continue;
                    String label=switch(line.substring(0,split)){
                        case "host" -> a.t("主机名","Hostname");
                        case "os" -> a.t("系统","OS");
                        case "load" -> a.t("负载","Load");
                        case "up" -> a.t("运行分钟","Uptime (min)");
                        case "mem" -> a.t("内存已用","Memory used");
                        case "disk" -> a.t("主目录磁盘已用","Home disk used");
                        default -> null;
                    };
                    if(label!=null)out.append("\n").append(label).append("   ").append(line.substring(split+1)).append("\n");
                }
                stats.setText(out.append("\n").append(data.isEmpty()?a.t("无法读取系统信息","System info unavailable"):
                        DateFormat.getTimeInstance().format(new Date())));
            });
        },"host-info").start();
    }
}
