package io.github.robotou.ssh;

import android.app.Instrumentation;
import android.content.Intent;
import android.os.Bundle;
import android.view.View;
import android.view.ViewGroup;
import android.view.inspector.WindowInspector;
import android.widget.*;
import com.termux.view.TerminalPane;
import java.nio.charset.StandardCharsets;
import java.util.*;
import java.util.function.BooleanSupplier;

/** API 29+ test AVD only. Optional SSH phase talks to the local test fixture. */
public final class NativeSmoke extends Instrumentation {
    private NativeActivity activity;
    private Bundle params;
    private String step;
    private boolean automatic;
    @Override public void onCreate(Bundle args){params=args;start();}
    private void stage(String label){
        step=label;
        Bundle b=new Bundle();b.putString("stage",label);sendStatus(1,b);
    }
    private void until(BooleanSupplier predicate) throws InterruptedException {
        long deadline=android.os.SystemClock.elapsedRealtime()+210000;
        while(android.os.SystemClock.elapsedRealtime()<deadline){
            boolean[] ok={false};
            runOnMainSync(()->ok[0]=predicate.getAsBoolean());
            if(ok[0])return;
            Thread.sleep(300);
        }
        throw new AssertionError("timeout");
    }
    private void collect(View view,List<View> all){
        if(!view.isShown())return;
        all.add(view);
        if(view instanceof ViewGroup g)for(int i=0;i<g.getChildCount();i++)collect(g.getChildAt(i),all);
    }
    private List<View> views(){
        List<View> all=new ArrayList<>();
        for(View w:WindowInspector.getGlobalWindowViews())collect(w,all);
        return all;
    }
    private boolean click(String label){
        for(View v:views())if(v instanceof TextView text && !(v instanceof EditText)&&label.contentEquals(text.getText())){
            while(!v.isClickable() && v.getParent() instanceof View parent)v=parent;
            return v.performClick();
        }
        return false;
    }
    private boolean accept(){
        for(View v:views())if(v.getId()==android.R.id.button1)return v.performClick();
        return false;
    }
    private void password() throws Exception{
        until(()->{
            for(View v:views())if(v instanceof EditText f && f.getHint()!=null &&
                f.getHint().toString().equals(activity.getString(R.string.password))){
                for(View item:views())if(item instanceof CheckBox remember && remember.getText().toString().equals(activity.getString(R.string.save_password))){
                    if(remember.isChecked())throw new AssertionError();
                    if(automatic)remember.setChecked(true);
                }
                f.setText(params.getString("testValue"));return accept();
            }
            return false;
        });
    }
    private void launch(){
        activity=(NativeActivity)startActivitySync(new Intent(getTargetContext(),NativeActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
    }
    private boolean contains(String s){
        return activity.current!=null && activity.current.buffer!=null && activity.current.buffer.text().contains(s);
    }
    private void testStore() throws Exception {
        CredentialStore store=activity.credentials;
        String id=UUID.randomUUID().toString();
        byte[] sample={1,0,5,7},part={9,0,0,12};
        String encrypted=CredentialStore.seal("fixture user",sample,part);
        long rev=store.revision(id);
        if(!store.publish(id,rev,encrypted))throw new AssertionError();
        try{
            byte[][] restored=store.read(id,"fixture user",true);
            if(!Arrays.equals(restored[0],sample)||!Arrays.equals(restored[1],part))throw new AssertionError();
            try{
                store.read(id,"other account",true);
                throw new AssertionError("credential binding");
            }catch(java.security.GeneralSecurityException expected){}
        }finally{store.remove(id);}
        if(store.publish(id,rev,encrypted)||store.has(id))throw new AssertionError("stale save");
    }
    @Override public void onStart(){
        Bundle result=new Bundle();
        try{
            stage("launch");
            launch();
            stage("keystore");
            testStore();
            stage("native form");
            until(()->click("＋ Host")||click("＋ 主机"));
            String port=params.getString("port","");
            boolean fixture=port.matches("[0-9]{4,5}") && params.containsKey("testValue");
            automatic="yes".equals(params.getString("auto"));
            String name="Fixture-"+port;
            until(()->{
                List<EditText> fields=new ArrayList<>();
                for(View v:views())if(v instanceof EditText field && field.getRootView()!=activity.getWindow().getDecorView())fields.add(field);
                if(fields.size()!=4)return false;
                fields.get(0).setText("10.0.2.2");fields.get(1).setText("android");fields.get(2).setText("65536");
                accept();
                if(fields.get(2).getError()==null)return false;
                if(!fixture){for(View v:views())if(v.getId()==android.R.id.button2)return v.performClick();return false;}
                fields.get(2).setText(port);fields.get(3).setText(name);return accept();
            });
            stage("terminal parser");
            TerminalPane.Buffer sample=new TerminalPane.Buffer(new TerminalPane.Listener(){
                public void write(byte[] data){}
                public void resize(int w,int h){}
                public void copy(){}
                public void paste(){}
                public void ctrlConsumed(){}
            });
            byte[] bytes="\033[31mRED\033[0m 中文\r\n123\rOK".getBytes(StandardCharsets.UTF_8);
            for(byte b:bytes)sample.append(new byte[]{b});
            if(!sample.text().contains("RED 中文") || !sample.text().contains("OK3"))throw new AssertionError();
            if(fixture){
                stage("open");
                until(()->click(name));
                password();
                stage("verify fixture host");
                until(()->click(activity.getString(R.string.trust)));
                stage("approve fixture install");
                until(()->click(activity.getString(R.string.install)));
                stage("wait for shell");
                until(()->contains("test session") && activity.pane.getWidth()>0);
                String profile=activity.current.host.optString("id");
                if(activity.credentials.has(profile)!=automatic)throw new AssertionError("opt in");
                if("yes".equals(params.getString("stream"))){
                    stage("stream");
                    runOnMainSync(()->activity.pane.type("stream\r"));
                    until(()->contains("stream-complete"));
                    if(!activity.current.buffer.text().contains("tick-120")
                        ||activity.current.buffer.text().contains("tick-1\n"))throw new AssertionError("scrollback limit");
                    stage("stream done");
                }
                runOnMainSync(()->activity.pane.type("run\r"));
                until(()->contains("started"));
                String label=activity.current.label();
                if(automatic){
                    stage("unexpected loss");
                    until(()->activity.current.waiting()||activity.current.automatic);
                    stage("auto-resume");
                    until(()->activity.current.state.equals("online")&&contains("finished"));
                    runOnMainSync(()->activity.pane.type("check\r"));
                    until(()->contains("connected"));
                    stage("stop retries");
                    runOnMainSync(()->activity.pane.type("cut\r"));
                    until(()->activity.current.waiting() && (click("Stop retrying")||click("停止重试")));
                    Thread.sleep(5200);
                    if(!activity.current.state.equals("offline"))throw new AssertionError("retry after stop");
                    stage("manual reopen with saved login");
                }
                stage("disconnect");
                runOnMainSync(()->{activity.detach(activity.current);activity.finish();});
                Thread.sleep(automatic?1000:8500);
                stage("reopen");
                launch();
                until(()->click(label));
                if(!automatic)password();
                stage("resume");
                until(()->contains("finished"));
                runOnMainSync(()->activity.pane.type("check\r"));
                until(()->contains("connected"));
                result.putString("session","offline output and input verified");
                NativeActivity.Tab tab=activity.current;
                runOnMainSync(()->activity.detach(tab));
                if(automatic){
                    stage("remove saved credential");
                    runOnMainSync(()->activity.clearCredentials(tab.host));
                    if(activity.credentials.has(profile))throw new AssertionError("still saved");
                    until(()->click(label));
                    until(()->{
                        for(View v:views())if(v instanceof EditText f && activity.getString(R.string.password).contentEquals(f.getHint()==null?"":f.getHint())){
                            for(View b:views())if(b.getId()==android.R.id.button2)return b.performClick();
                        }
                        return false;
                    });
                    result.putString("automatic","saved login, interruption, stop, reopen and removal verified");
                }
            }
            result.putString("native","ok");finish(-1,result);
        }catch(Throwable e){result.putString("failure",step+" "+e.getClass().getSimpleName());finish(0,result);}
    }
}
