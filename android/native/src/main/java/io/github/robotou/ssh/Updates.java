package io.github.robotou.ssh;

import android.app.AlertDialog;
import android.content.*;
import android.content.pm.*;
import android.net.Uri;
import android.widget.*;
import org.json.*;
import java.io.*;
import java.net.*;
import java.security.MessageDigest;
import java.util.*;
import javax.net.ssl.HttpsURLConnection;

final class Updates {
    static final String API="https://api.github.com/repos/12Tall/robotou/releases?per_page=50";
    private static final String BASE="https://github.com/12Tall/robotou/releases/download/";
    private static final String APK="application/vnd.android.package-archive";
    private static final int LIMIT=128*1024*1024;
    private final NativeActivity a;
    private final SharedPreferences prefs;
    private boolean checking,downloading;
    private Button banner;
    private Release available;

    Updates(NativeActivity a,SharedPreferences prefs){this.a=a;this.prefs=prefs;}
    static final class Release {
        final String version,url,digest;
        final long size;
        Release(String version,String url,String digest,long size){
            this.version=version;this.url=url;this.digest=digest;this.size=size;
        }
    }
    static int compare(String v,String base){
        String[] parts=v.split("\\."),other=base.split("\\.");
        for(int i=0;i<3;i++){
            int delta=Integer.compare(Integer.parseInt(parts[i]),Integer.parseInt(other[i]));
            if(delta!=0)return delta;
        }
        return 0;
    }
    static Release latest(String json,String current) throws JSONException {
        JSONArray releases=new JSONArray(json);
        Release best=null;
        for(int i=0;i<releases.length();i++){
            JSONObject item=releases.optJSONObject(i);
            if(item==null||item.optBoolean("draft"))continue;
            String tag=item.optString("tag_name");
            if(!tag.matches("android-v[0-9]{1,6}\\.[0-9]{1,6}\\.[0-9]{1,6}"))continue;
            String version=tag.substring("android-v".length());
            if(compare(version,best==null?current:best.version)<=0)continue;
            String name="robotou-android-"+version+".apk",url=BASE+tag+"/"+name;
            JSONArray assets=item.optJSONArray("assets");
            if(assets==null)continue;
            for(int j=0;j<assets.length();j++){
                JSONObject asset=assets.optJSONObject(j);
                if(asset==null||!name.equals(asset.optString("name"))||!"uploaded".equals(asset.optString("state"))
                        ||!url.equals(asset.optString("browser_download_url")))continue;
                String digest=asset.optString("digest");
                long size=asset.optLong("size");
                if(digest.matches("sha256:[a-f0-9]{64}")&&size>0&&size<=LIMIT)
                    best=new Release(version,url,digest.substring(7),size);
            }
        }
        return best;
    }
    private static void fetch(String url,OutputStream out,long limit,MessageDigest hash) throws Exception {
        URL next=new URL(url);
        for(int i=0;i<5;i++){
            if(!"https".equals(next.getProtocol())||!Arrays.asList("api.github.com","github.com",
                    "release-assets.githubusercontent.com","objects.githubusercontent.com").contains(next.getHost()))break;
            HttpsURLConnection conn=(HttpsURLConnection)next.openConnection();
            try{
                conn.setRequestProperty("User-Agent","robotou-android/"+BuildConfig.VERSION_NAME);
                conn.setInstanceFollowRedirects(false);conn.setConnectTimeout(12000);conn.setReadTimeout(25000);
                int code=conn.getResponseCode();
                if(code>=300&&code<400){next=new URL(next,conn.getHeaderField("Location"));continue;}
                if(code!=200)throw new IOException();
                try(InputStream in=conn.getInputStream()){
                    byte[] buf=new byte[65536];long total=0;
                    int n;
                    while((n=in.read(buf))!=-1){
                        if((total+=n)>limit)throw new IOException();
                        if(hash!=null)hash.update(buf,0,n);
                        out.write(buf,0,n);
                    }
                    if(hash!=null&&total!=limit)throw new IOException();
                }
                return;
            }finally{conn.disconnect();}
        }
        throw new IOException();
    }
    void settings(){
        CheckBox auto=new CheckBox(a);
        auto.setText(a.t("每天自动检查 GitHub 更新","Check GitHub daily"));
        auto.setChecked(prefs.getBoolean("autoUpdate",true));
        auto.setOnCheckedChangeListener((v,on)->prefs.edit().putBoolean("autoUpdate",on).apply());
        new AlertDialog.Builder(a).setTitle("robotou · "+BuildConfig.VERSION_NAME).setView(auto)
                .setPositiveButton(a.t("立即检查","Check now"),(d,w)->check(true))
                .setNegativeButton(android.R.string.ok,null).show();
    }
    private String cachedVersion(){return prefs.getString("available","");}
    void attach(LinearLayout body){
        banner=a.button("",this::prompt);body.addView(banner);display();
    }
    private void display(){
        String v=available==null?cachedVersion():available.version;
        boolean ready=v.matches("[0-9]{1,6}\\.[0-9]{1,6}\\.[0-9]{1,6}")&&compare(v,BuildConfig.VERSION_NAME)>0;
        banner.setVisibility(ready?android.view.View.VISIBLE:android.view.View.GONE);
        String label=(downloading?a.t("下载中… ","Downloading… "):a.t("发现新版本 ","Update available "))+v;
        banner.setText(label);
    }
    void check(boolean manual){
        long age=System.currentTimeMillis()-prefs.getLong("checked",0);
        if(!manual&&(!prefs.getBoolean("autoUpdate",true)||(age>=0&&age<86400000L)))return;
        if(checking||downloading){if(manual)a.toast(a.t("正在处理…","Working…"));return;}
        checking=true;
        if(manual)a.toast(a.t("正在检查更新…","Checking for updates…"));
        new Thread(()->{
            try{
                ByteArrayOutputStream response=new ByteArrayOutputStream();
                fetch(API,response,4*1024*1024,null);
                Release result=latest(response.toString("UTF-8"),BuildConfig.VERSION_NAME);
                a.runOnUiThread(()->{
                    if(a.isDestroyed()||a.isFinishing())return;
                    prefs.edit().putLong("checked",System.currentTimeMillis()).putString("available",result==null?"":result.version).apply();
                    checking=false;available=result;display();
                    if(manual && result==null)a.toast(a.t("没有可用更新","No update available"));
                    if(manual && result!=null)prompt();
                });
            }catch(Exception error){
                a.runOnUiThread(()->{checking=false;if(manual)a.toast(a.t("无法检查 GitHub 更新","GitHub check failed"));});
            }
        },"update-check").start();
    }
    private void prompt(){
        Release r=available;
        if(downloading)return;
        if(r==null){check(true);return;}
        new AlertDialog.Builder(a).setTitle("robotou "+r.version)
                .setMessage("GitHub · 12Tall/robotou\n"+android.text.format.Formatter.formatFileSize(a,r.size)+"\n"+
                        a.t("校验安装包后交给系统安装。","Verify the APK and open the system installer."))
                .setNegativeButton(android.R.string.cancel,null)
                .setPositiveButton(a.t("下载更新","Download"),(d,w)->download(r)).show();
    }
    static boolean verified(PackageManager pm,String pkg,File file,String version) throws Exception {
        int flag=PackageManager.GET_SIGNING_CERTIFICATES;
        PackageInfo current=pm.getPackageInfo(pkg,flag);
        PackageInfo next=pm.getPackageArchiveInfo(file.getAbsolutePath(),flag);
        return next!=null&&pkg.equals(next.packageName)&&version.equals(next.versionName)
                &&next.getLongVersionCode()>current.getLongVersionCode()
                &&next.signingInfo!=null&&current.signingInfo!=null
                &&Arrays.equals(current.signingInfo.getApkContentsSigners(),next.signingInfo.getApkContentsSigners());
    }
    private void download(Release r){
        if(downloading)return;
        downloading=true;display();
        new Thread(()->{
            File tmp=null;
            try{
                tmp=File.createTempFile("update-",".apk",a.getCacheDir());
                MessageDigest hash=MessageDigest.getInstance("SHA-256");
                try(OutputStream out=new FileOutputStream(tmp)){fetch(r.url,out,r.size,hash);}
                String actual=String.format(Locale.ROOT,"%064x",new java.math.BigInteger(1,hash.digest()));
                if(!actual.equals(r.digest)||!verified(a.getPackageManager(),a.getPackageName(),tmp,r.version)
                        ||!tmp.renameTo(UpdateProvider.file(a)))throw new IOException();
                a.runOnUiThread(()->{
                    downloading=false;display();
                    if(a.isFinishing()||a.isDestroyed())return;
                    Uri uri=Uri.parse("content://"+a.getPackageName()+".updates/update.apk");
                    try{a.startActivity(new Intent(Intent.ACTION_VIEW).setDataAndType(uri,APK)
                            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION));}
                    catch(RuntimeException unavailable){a.toast(a.t("无法打开系统安装器","Installer unavailable"));}
                });
            }catch(Exception error){
                a.runOnUiThread(()->{downloading=false;display();a.toast(a.t("下载或签名校验失败，已停止更新","Download or APK verification failed"));});
            }finally{if(tmp!=null&&tmp.exists())tmp.delete();}
        },"update-download").start();
    }
}
