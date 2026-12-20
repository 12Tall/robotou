package io.github.robotou.ssh;

import android.app.Instrumentation;
import android.content.Intent;
import android.os.Bundle;
import android.view.KeyEvent;
import android.view.MotionEvent;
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
        rev=store.revision(id);
        if(!store.stageDeviceKey(id,rev,encrypted)||!store.selectDeviceKey(id,rev,"test")||
                !store.has(id)||!store.usesDeviceKey(id))throw new AssertionError("device login");
        if(!store.selectDeviceKey(id,rev+1,null)||store.has(id)||!store.hasDeviceKey(id))
            throw new AssertionError("original login");
        store.remove(id);
        if(store.hasDeviceKey(id)||store.stageDeviceKey(id,rev+2,encrypted))
            throw new AssertionError("stale device key");
    }
    private void inputTest(){
        StringBuilder sent=new StringBuilder();
        TerminalPane pane=new TerminalPane(activity,new TerminalPane.Buffer(new TerminalPane.Listener(){
            public void write(byte[] bytes){sent.append(new String(bytes,StandardCharsets.UTF_8));}
            public void resize(int w,int h){}
            public void copy(){}
            public void paste(){}
            public void modifiersConsumed(){}
        }));
        pane.toggleShift();
        pane.onCreateInputConnection(new android.view.inputmethod.EditorInfo()).commitText("a",1);
        pane.type("b");
        pane.toggleShift();pane.type("1");
        pane.toggleShift();pane.type(".");
        pane.toggleShift();pane.key(KeyEvent.KEYCODE_TAB,0);
        pane.toggleCtrl();pane.toggleShift();pane.key(KeyEvent.KEYCODE_DPAD_LEFT,0);
        pane.toggleCtrl();pane.type("c");
        DirectionPad pad=new DirectionPad(10,code->pane.key(code,0));
        Button button=new Button(activity);
        int[] taps={0};
        button.setOnClickListener(v->taps[0]++);
        for(int[] event:new int[][]{{MotionEvent.ACTION_DOWN,0},{MotionEvent.ACTION_MOVE,21},{MotionEvent.ACTION_UP,21},
                {MotionEvent.ACTION_DOWN,0},{MotionEvent.ACTION_CANCEL,0},{MotionEvent.ACTION_DOWN,0},{MotionEvent.ACTION_UP,1}}){
            MotionEvent e=MotionEvent.obtain(0,0,event[0],event[1],0,0);
            pad.onTouch(button,e);
            e.recycle();
        }
        if(!sent.toString().equals("Ab!>\033[Z\033[1;6D\003\033[C\033[C")||taps[0]!=1||pane.ctrl()||pane.shift())
            throw new AssertionError("modifiers");
    }
    private void captureTerminal() throws Exception {
        waitForIdleSync();
        android.graphics.Bitmap image=getUiAutomation().takeScreenshot();
        if(image==null)throw new AssertionError("capture failed");
        try{
            int[] pos=new int[2];
            runOnMainSync(()->activity.pane.getLocationOnScreen(pos));
            int ink=0;
            for(int y=pos[1];y<pos[1]+activity.pane.getHeight();y++)
                for(int x=0;x<image.getWidth();x++)if((image.getPixel(x,y)&0xffffff)!=0)ink++;
            if(ink<20)throw new AssertionError("blank terminal capture");
            if("yes".equals(params.getString("capture"))){
                try(var out=activity.openFileOutput("fixture-terminal.png",android.content.Context.MODE_PRIVATE)){
                    image.compress(android.graphics.Bitmap.CompressFormat.PNG,100,out);
                }
            }
        }finally{image.recycle();}
    }
    private void keyboardTest(){
        Button pad=null;
        for(View v:views())if(v instanceof Button b && "↕↔".contentEquals(b.getText()))pad=b;
        if(pad==null || !activity.pane.hasFocus())throw new AssertionError("pad");
        for(String key:"1234567890.".split("")){
            if(key.isEmpty())continue;
            boolean visible=false;
            for(View v:views())if(v instanceof Button b && key.contentEquals(b.getText())){
                android.graphics.Rect r=new android.graphics.Rect();
                visible=b.getLocalVisibleRect(r) && r.width()>=b.getWidth()/2;
            }
            if(!visible)throw new AssertionError("numeric row");
        }
        if(!click("Shift")||!click("!")||activity.pane.shift())throw new AssertionError("shift");
        float step=activity.getResources().getDisplayMetrics().density*19;
        for(int[] dir:new int[][]{{0,-1},{0,1},{-1,0},{1,0}}){
            for(int a:new int[]{MotionEvent.ACTION_DOWN,MotionEvent.ACTION_MOVE,MotionEvent.ACTION_UP}){
                float d=a==MotionEvent.ACTION_DOWN?0:step;
                MotionEvent e=MotionEvent.obtain(0,0,a,20+d*dir[0],20+d*dir[1],0);
                pad.dispatchTouchEvent(e);e.recycle();
            }
        }
        if(!activity.pane.hasFocus())throw new AssertionError("focus");
        activity.pane.type("\025");
    }
    private void keyLogin(String profile) throws Exception {
        for(int attempt=0;attempt<4;attempt++){
            stage("device key "+attempt);
            until(()->click("•••"));
            until(()->{
                for(View v:views())if(v instanceof ListView list){
                    for(int i=0;i<list.getCount();i++)if(list.getItemAtPosition(i).toString().contains("ssh-copy-id"))
                        return list.performItemClick(list.getChildAt(i),i,list.getItemIdAtPosition(i));
                }
                return false;
            });
            if(attempt==0){
                until(()->{for(View v:views())if(v.getId()==android.R.id.button2)return v.performClick();return false;});
                if(activity.credentials.hasDeviceKey(profile))throw new AssertionError("cancel");
                continue;
            }
            long revision=activity.credentials.revision(profile);
            until(this::accept);
            until(this::accept);
            if(attempt==1){
                if(!activity.credentials.hasDeviceKey(profile)||activity.credentials.usesDeviceKey(profile)
                        ||activity.credentials.revision(profile)!=revision)throw new AssertionError("failed verification");
                continue;
            }
            if(!activity.credentials.usesDeviceKey(profile)||activity.credentials.revision(profile)<=revision)
                throw new AssertionError("key not enabled");
        }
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
            boolean keyLogin="yes".equals(params.getString("keyLogin"));
            boolean autoInstall=keyLogin || automatic;
            String name="Fixture-"+port;
            if(keyLogin){
                stage("switch to plain SSH and enable automatic installation");
                until(()->{
                    for(View v:views())if(v instanceof Spinner mode && mode.getCount()==3){
                        mode.setSelection(2);return true;
                    }
                    return false;
                });
                until(()->{
                    for(View v:views())if(v instanceof CheckBox b && activity.getString(R.string.auto_install).contentEquals(b.getText())
                            && !b.isChecked()){b.performClick();return true;}
                    return false;
                });
            }
            until(()->{
                List<EditText> fields=new ArrayList<>();
                for(View v:views())if(v instanceof EditText field && field.getRootView()!=activity.getWindow().getDecorView())fields.add(field);
                if(fields.size()!=4)return false;
                fields.get(0).setText("10.0.2.2");fields.get(1).setText("android");fields.get(2).setText("65536");
                accept();
                if(fields.get(2).getError()==null)return false;
                if(!fixture){for(View v:views())if(v.getId()==android.R.id.button2)return v.performClick();return false;}
                CheckBox install=null;
                for(View v:views())if(v instanceof CheckBox b && activity.getString(R.string.auto_install).contentEquals(b.getText()))
                    install=b;
                if(install==null || !install.isChecked())throw new AssertionError("install default");
                if(!autoInstall)install.performClick();
                fields.get(2).setText(port);fields.get(3).setText(name);return accept();
            });
            stage("terminal input");
            runOnMainSync(this::inputTest);
            stage("terminal parser");
            TerminalPane.Buffer sample=new TerminalPane.Buffer(new TerminalPane.Listener(){
                public void write(byte[] data){}
                public void resize(int w,int h){}
                public void copy(){}
                public void paste(){}
                public void modifiersConsumed(){}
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
                if(!autoInstall){
                    stage("approve fixture install");
                    until(()->click(activity.getString(R.string.install)));
                }
                stage("wait for shell");
                until(()->contains("test session") && activity.pane.getWidth()>0);
                String profile=activity.current.host.optString("id");
                if(activity.credentials.has(profile)!=automatic)throw new AssertionError("opt in");
                if(!"robotou".equals(activity.current.mode) || activity.current.remote.isEmpty()
                        || activity.current.host.optBoolean("autoInstall")!=autoInstall)throw new AssertionError("robotou mode");
                if(keyLogin){
                    stage("keyboard");
                    captureTerminal();
                    runOnMainSync(this::keyboardTest);
                    keyLogin(profile);
                }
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
                if(!automatic&&!keyLogin)password();
                stage("resume");
                until(()->contains("finished"));
                if(activity.current.host.optBoolean("autoInstall")!=autoInstall)
                    throw new AssertionError("saved install setting");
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
