package io.github.robotou.ssh;

import android.app.AlertDialog;
import android.content.SharedPreferences;
import android.graphics.Insets;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.os.Build;
import android.os.Bundle;
import android.net.ConnectivityManager;
import android.net.Network;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.text.*;
import android.view.*;
import android.view.inputmethod.InputMethodManager;
import android.widget.*;
import com.termux.view.TerminalPane;
import org.json.*;
import java.util.*;
import static android.view.ViewGroup.LayoutParams.*;
import static io.github.robotou.ssh.TerminalSignals.Signal;

public final class NativeActivity extends SshActivity {
    static final int BG=0xff10151b, CARD=0xff1b232d, INK=0xffeef3f8, MUTE=0xffa7bacb,
            GOLD=0xffffad70, GREEN=0xff7de1bf;
    static final String ROBOTOU="robotou";
    static final class Tab {
        final String id,mode;
        final JSONObject host;
        String alias="",directory="",remote="",state="offline";
        boolean unread,started,automatic,resuming;
        TerminalSignals signals=new TerminalSignals();
        Signal signal=Signal.NONE;
        int attempts;
        long since,outputSerial;
        Runnable timer;
        boolean waiting(){return "waiting".equals(state);}
        SessionShutdown ending;
        TerminalPane.Buffer buffer;
        Tab(JSONObject h,String id,String mode){host=h;this.id=id;this.mode=mode;}
        boolean active(){return switch(state){case "waiting","connecting","installing","opening","online","ending" -> true;default -> false;};}
        boolean persistent(){return !mode.equals("plain");}
        String label(){return !alias.isEmpty()?alias:title(host)+"  ·  "+(remote.isEmpty()?id.substring(27):remote.startsWith("robotou-phone-")?remote.substring(remote.length()-5):remote);}
    }
    private final List<JSONObject> hosts=new ArrayList<>();
    private final List<Tab> records=new ArrayList<>();
    private SharedPreferences store;
    private FrameLayout root;
    private LinearLayout listing;
    private EditText filter;
    private TextView status,heading;
    private LinearLayout keyboard;
    private RemoteBrowser browser;
    private int documentRequest=1024;
    int nextDocumentRequest(){return ++documentRequest;}
    private Updates updates;
    private Button retry,ctrl,shift,tabsButton;
    private long lastBuzz=-3000;
    private final Map<Button,String> printable=new LinkedHashMap<>();
    private boolean cn;
    private final Set<String> installingKeys=new HashSet<>();
    Tab current;
    TerminalPane pane;

    String t(String zh,String en){return cn?zh:en;}
    int dp(int v){return Math.round(v*getResources().getDisplayMetrics().density);}
    private static String id(){return UUID.randomUUID().toString().replace("-","");}
    private static String title(JSONObject h){return h.optString("name").isEmpty()?h.optString("host"):h.optString("name");}
    static String address(JSONObject h){return h.optString("user")+"@"+h.optString("host")+":"+h.optInt("port");}
    private static JSONObject json(Object... pairs){
        JSONObject data=new JSONObject();
        try{for(int i=0;i<pairs.length;i+=2)data.put((String)pairs[i],pairs[i+1]);}
        catch(JSONException bad){throw new IllegalArgumentException(bad);}
        return data;
    }
    private void action(JSONObject data){
        try{receive(data);}catch(JSONException|IllegalArgumentException invalid){toast(t("请求无效","Invalid request"));}
    }
    @Override protected void onCreate(Bundle saved){
        super.onCreate(saved);
        cn=getResources().getConfiguration().getLocales().get(0).getLanguage().equals("zh");
        credentials=new CredentialStore(this);
        store=getSharedPreferences("library",MODE_PRIVATE);
        updates=new Updates(this,store);
        root=new FrameLayout(this);
        root.setBackgroundColor(BG);
        if(Build.VERSION.SDK_INT>=30){
            getWindow().setDecorFitsSystemWindows(false);
            root.setOnApplyWindowInsetsListener((v,i)->{
                Insets a=i.getInsets(WindowInsets.Type.systemBars()|WindowInsets.Type.displayCutout()|WindowInsets.Type.ime());
                v.setPadding(a.left,a.top,a.right,a.bottom);
                return WindowInsets.CONSUMED;
            });
        }
        setContentView(root);
        try{
            JSONObject db=new JSONObject(store.getString("data","{\"hosts\":[],\"records\":[]}"));
            JSONArray all=db.getJSONArray("hosts"),savedTabs=db.getJSONArray("records");
            for(int i=0;i<all.length();i++) hosts.add(all.getJSONObject(i));
            for(int i=0;i<savedTabs.length();i++){
                JSONObject item=savedTabs.getJSONObject(i);
                for(JSONObject h:hosts)if(h.optString("id").equals(item.getString("host"))){
                    Tab tab=new Tab(h,item.getString("id"),item.getString("mode"));
                    tab.alias=item.optString("alias");tab.remote=item.optString("remote");tab.started=true;records.add(tab);break;
                }
            }
        }catch(JSONException bad){toast(t("主机记录无法读取","Could not read saved hosts"));}
        home();
        if(Build.VERSION.SDK_INT>=33)getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                android.window.OnBackInvokedDispatcher.PRIORITY_DEFAULT,this::onBackPressed);
    }
    private void save(){
        JSONArray sessions=new JSONArray();
        for(Tab s:records)if(s.started&&s.persistent())sessions.put(json("id",s.id,"host",s.host.optString("id"),"mode",s.mode,"alias",s.alias,"remote",s.remote));
        store.edit().putString("data",json("hosts",new JSONArray(hosts),"records",sessions).toString()).apply();
    }
    LinearLayout box(boolean horizontal){
        LinearLayout l=new LinearLayout(this);
        l.setOrientation(horizontal?LinearLayout.HORIZONTAL:LinearLayout.VERTICAL);
        if(horizontal)l.setGravity(Gravity.CENTER_VERTICAL);
        return l;
    }
    void expand(LinearLayout box,View v){
        boolean row=box.getOrientation()==LinearLayout.HORIZONTAL;
        box.addView(v,new LinearLayout.LayoutParams(row?0:MATCH_PARENT,row?WRAP_CONTENT:0,1));
    }
    TextView text(String s,int size,int color){
        TextView v=new TextView(this);
        v.setText(s);v.setTextSize(size);v.setTextColor(color);
        v.setPadding(dp(8),dp(5),dp(8),dp(5));
        v.setMaxLines(2);v.setEllipsize(TextUtils.TruncateAt.END);
        return v;
    }
    GradientDrawable fill(int color){
        GradientDrawable d=new GradientDrawable();d.setColor(color);d.setCornerRadius(dp(12));return d;
    }
    Button button(String label,Runnable click){
        Button b=new Button(this,null,android.R.attr.borderlessButtonStyle);
        b.setAllCaps(false);b.setText(label);b.setTextColor(GOLD);b.setTextSize(15);
        b.setMinWidth(dp(48));b.setMinimumWidth(dp(48));b.setMinimumHeight(dp(48));b.setPadding(dp(10),0,dp(10),0);
        b.setOnClickListener(v->click.run());return b;
    }
    void toast(String s){Toast.makeText(this,s,Toast.LENGTH_SHORT).show();}
    void ask(String title,String note,Runnable yes){
        new AlertDialog.Builder(this).setTitle(title).setMessage(note).setNegativeButton(android.R.string.cancel,null)
                .setPositiveButton(android.R.string.ok,(d,w)->yes.run()).show();
    }
    void menu(String title,String[] labels,Runnable... steps){
        new AlertDialog.Builder(this).setTitle(title).setItems(labels,(d,i)->steps[i].run()).show();
    }
    EditText input(String hint,String value,int kind){
        EditText f=new EditText(this);
        f.setHint(hint);f.setInputType(kind);f.setSingleLine();f.setText(value);f.setTextSize(16);
        f.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);f.setMinHeight(dp(48));return f;
    }
    private void hideKeyboard(){
        getSystemService(InputMethodManager.class).hideSoftInputFromWindow(root.getWindowToken(),0);
    }
    private void retirePane(){
        if(browser!=null){browser.close();browser=null;}
        if(pane!=null)pane.retire();
    }
    private void leave(){
        retirePane();
        if(current!=null&&(!current.active()||current.waiting())){
            current.buffer=null;
            if(!current.started||!current.persistent())records.remove(current);
        }
        current=null;pane=null;keyboard=null;ctrl=shift=null;printable.clear();retry=null;status=null;
        root.removeAllViews();
    }
    void home(){
        hideKeyboard();leave();
        LinearLayout body=box(false),header=box(true);
        body.setPadding(dp(12),dp(10),dp(12),0);
        TextView brand=text("robotou",23,INK);brand.setTypeface(Typeface.MONOSPACE,Typeface.BOLD);
        expand(header,brand);
        Button settings=button("⚙",()->menu("robotou · "+BuildConfig.VERSION_NAME,
                new String[]{t("热键排序","Arrange keys"),t("检查更新","Updates"),t("状态提醒","Activity alerts"),t("帮助","Help")},
                this::arrange,updates::settings,this::alertSettings,this::help));
        settings.setContentDescription(t("设置","Settings"));header.addView(settings);
        Button add=button(t("＋ 主机","＋ Host"),()->edit(null));
        add.setBackground(fill(GOLD));add.setTextColor(BG);
        header.addView(add);
        body.addView(header);
        updates.attach(body);
        filter=input(t("搜索主机、地址或用户","Search hosts, addresses or users"),"",InputType.TYPE_CLASS_TEXT);
        filter.setVisibility(hosts.isEmpty()?View.GONE:View.VISIBLE);
        filter.addTextChangedListener(new TextWatcher(){
            public void beforeTextChanged(CharSequence s,int a,int b,int c){}
            public void onTextChanged(CharSequence s,int a,int b,int c){}
            public void afterTextChanged(Editable s){render();}
        });
        body.addView(filter);
        ScrollView scroll=new ScrollView(this);
        listing=box(false);scroll.addView(listing);expand(body,scroll);
        root.addView(body);render();
    }
    private void section(String label){
        TextView v=text(label,14,MUTE);v.setPadding(dp(8),dp(22),0,dp(10));listing.addView(v);
    }
    private void row(Object item,String name,String detail,boolean online,Runnable open,Runnable more){
        LinearLayout line=box(true),caption=box(false);
        line.setBackground(fill(CARD));line.setPadding(dp(5),dp(6),0,dp(6));
        TextView top=text(name,17,online?GREEN:INK);top.setTypeface(Typeface.DEFAULT_BOLD);
        caption.addView(top);caption.addView(text(detail,13,MUTE));
        caption.setTag(item);caption.setFocusable(true);caption.setOnClickListener(v->open.run());
        caption.setOnLongClickListener(v->{more.run();return true;});
        expand(line,caption);
        Button dots=button("•••",more);dots.setContentDescription(t("操作 ","Actions ")+name);line.addView(dots);
        LinearLayout.LayoutParams lp=new LinearLayout.LayoutParams(MATCH_PARENT,WRAP_CONTENT);lp.bottomMargin=dp(8);
        listing.addView(line,lp);
    }
    private void render(){
        if(current!=null)return;
        listing.removeAllViews();
        if(hosts.isEmpty()){
            TextView mark=text("❯_",42,GREEN);mark.setTypeface(Typeface.MONOSPACE);
            mark.setPadding(dp(10),dp(68),0,dp(14));listing.addView(mark);
            listing.addView(text(t("连接第一台主机","Connect your first host"),23,INK));
            listing.addView(text(t("通过 SSH 直连。使用 robotou，断线后仍可接回原终端。","Connect over SSH. With robotou, your shell stays on the host when you disconnect."),15,MUTE));
            listing.addView(button(t("添加主机","Add host"),()->edit(null)));return;
        }
        String q=filter.getText().toString().trim().toLowerCase(Locale.ROOT);
        boolean first=true;
        for(Tab s:records){
            if(!(s.label()+address(s.host)).toLowerCase(Locale.ROOT).contains(q))continue;
            if(first){section(t("会话","Sessions"));first=false;}
            row(s,s.label(),badge(s)+(s.unread?"● ":"")+stateLabel(s)+" · "+address(s.host),s.state.equals("online"),()->open(s),()->sessionMenu(s));
        }
        first=true;
        for(JSONObject h:hosts){
            if(!(title(h)+address(h)).toLowerCase(Locale.ROOT).contains(q))continue;
            if(first){section(t("已保存的主机","Saved hosts"));first=false;}
            row(h,title(h),address(h)+" · "+h.optString("mode"),false,()->start(h),()->hostMenu(h));
        }
        if(listing.getChildCount()==0)listing.addView(button(t("清除搜索","Clear search"),()->filter.setText("")));
    }
    private final Handler reconnects=new Handler(Looper.getMainLooper());
    private ConnectivityManager connectivity;
    private boolean foreground,watching;
    private final ConnectivityManager.NetworkCallback networkEvents=new ConnectivityManager.NetworkCallback(){
        @Override public void onAvailable(Network network){scheduleWaiting();}
    };

    @Override protected void onStart(){
        super.onStart();
        foreground=true;
        updates.check(false);
        connectivity=getSystemService(ConnectivityManager.class);
        try{
            connectivity.registerDefaultNetworkCallback(networkEvents,reconnects);
            watching=true;
        }catch(RuntimeException unavailable){watching=false;}
        scheduleWaiting();
    }
    @Override protected void onStop(){
        foreground=false;
        if(watching)connectivity.unregisterNetworkCallback(networkEvents);
        watching=false;
        for(Tab s:records)cancelTimer(s);
        super.onStop();
    }

    private boolean eligible(Tab s){
        return s.started && s.persistent() && s.host.optBoolean("auto",true)
                && credentials.has(s.host.optString("id"))
                && (!ROBOTOU.equals(s.mode)||RobotouServer.valid(s.remote));
    }
    private void cancelTimer(Tab s){
        if(s.timer!=null)reconnects.removeCallbacks(s.timer);
        s.timer=null;
    }
    private void scheduleWaiting(){
        if(foreground)for(Tab s:records)if(s.waiting())schedule(s);
    }
    private boolean hasNetwork(){
        // SSH hosts may be LAN-only. Internet validation is not required.
        return !watching || connectivity.getActiveNetwork()!=null;
    }
    private void schedule(Tab s){
        if(!foreground || !s.waiting() || s.timer!=null || !hasNetwork())return;
        s.timer=()->{
            s.timer=null;
            if(!foreground || !s.waiting() || !records.contains(s) || !hasNetwork())return;
            if(!eligible(s)){stopRetry(s);return;}
            s.attempts++;
            s.automatic=true;
            s.state="offline";
            if(s==current)open(s);
            else{
                s.buffer=createBuffer(s);
                activate(s);
            }
        };
        reconnects.postDelayed(s.timer,Math.min(30000,2000L<<s.attempts));
    }
    void stopRetry(Tab s){
        cancelTimer(s);
        if(s.automatic && s.active() && !s.waiting())
            action(json("action","detach","id",s.id));
        s.automatic=false;
        s.state="offline";
        if(current!=s)s.buffer=null;
        update();
    }
    private String badge(Tab s){
        if(!store.getBoolean("alerts",true))return "";
        return switch(s.signal){
            case ATTENTION -> "⚠ "+t("待查看","Attention")+" · ";
            case DONE -> "✓ "+t("已完成","Done")+" · ";
            case FAILED -> "✕ "+t("异常结束","Failed")+" · ";
            case RUNNING -> "▶ ";
            default -> "";
        };
    }
    private void alertSettings(){
        String[] keys={"alerts","vibrate"};
        boolean[] flags={store.getBoolean(keys[0],true),store.getBoolean(keys[1],true)};
        new AlertDialog.Builder(this).setTitle(t("状态提醒","Activity alerts"))
            .setMultiChoiceItems(new String[]{t("会话图标","Session icons"),t("短振动","Short vibration")},flags,(d,i,on)->flags[i]=on)
            .setNegativeButton(android.R.string.cancel,null)
            .setPositiveButton(t("保存","Save"),(d,w)->{
                store.edit().putBoolean(keys[0],flags[0]).putBoolean(keys[1],flags[1]).apply();
                if(!flags[0])for(Tab tab:records)tab.signal=Signal.NONE;
                update();
            }).show();
    }
    private void signal(Tab tab,Signal next){
        if(next==tab.signal)return;
        tab.signal=next;
        update();
        long now=SystemClock.elapsedRealtime();
        if(next==Signal.NONE||next==Signal.RUNNING||now-lastBuzz<2000||!store.getBoolean("vibrate",true))return;
        lastBuzz=now;
        android.os.Vibrator vibrator=getSystemService(android.os.Vibrator.class);
        if(vibrator!=null&&vibrator.hasVibrator())
            vibrator.vibrate(android.os.VibrationEffect.createOneShot(70,android.os.VibrationEffect.DEFAULT_AMPLITUDE));
    }
    private void onConnectionState(Tab s,String value){
        boolean established="online".equals(s.state);
        s.state=value;
        if(established&&"finished".equals(value))signal(s,Signal.DONE);
        if(established&&"failed".equals(value))signal(s,Signal.FAILED);
        if("online".equals(value)){
            s.signal=Signal.NONE;s.signals=new TerminalSignals();
            s.since=SystemClock.elapsedRealtime();
            s.automatic=false;
        }else if(!s.active()){
            if(established && SystemClock.elapsedRealtime()-s.since>=30000)s.attempts=0;
            boolean transientLoss="offline".equals(value) || (s.automatic && "probeFailed".equals(value));
            if((established||s.automatic) && transientLoss && eligible(s)){
                s.state=s.attempts<5?"waiting":"exhausted";
                schedule(s);
            }
            s.automatic=false;
        }
    }
    private void stopPending(JSONObject h){
        for(Tab s:records)if(s.host==h&&(s.waiting()||s.automatic))stopRetry(s);
    }
    void clearCredentials(JSONObject h){
        credentials.remove(h.optString("id"));
        stopPending(h);
    }
    @Override protected void pinForgotten(String endpoint){
        for(JSONObject h:hosts)if(endpoint.equals(SshConnection.endpoint(h.optString("host"),h.optInt("port"))))
            clearCredentials(h);
    }
    private void manageCredentials(JSONObject h){
        String kind=h.optBoolean("key")?t("私钥与口令","Private key and passphrase"):t("密码","Password");
        String profile=h.optString("id");
        boolean device=credentials.hasDeviceKey(profile);
        boolean saved=credentials.has(profile)||device;
        String note=saved?t("清除后，下次连接可输入新密码或选择新私钥。已连接的终端保持在线。","Clear to enter a new password or select a new key next time. Live connections stay open.")
                :t("未保存。下次登录时可勾选加密保存。","Nothing saved. Opt in when signing in.");
        boolean enabled=credentials.usesDeviceKey(profile);
        if(device){
            kind=t("本机 SSH 密钥","Device SSH key");
            note=(enabled?t("正在使用本机密钥","Using device key")+"\n"+credentials.fingerprint(profile)
                    :t("未启用。可从在线会话重试安装。","Inactive. Retry installation from an online session."))
                    +"\n\n"+t("清除会删除本机私钥及此主机保存的其他凭据。请先确认有其他登录方式。远端公钥会保留。",
                    "Clearing deletes the device key and other saved credentials for this host. Check you have another way in. The remote public key stays.");
        }
        AlertDialog.Builder b=new AlertDialog.Builder(this).setTitle(kind+" · "+title(h))
            .setMessage(address(h)+"\n\n"+note).setNegativeButton(android.R.string.cancel,null);
        if(enabled)b.setNeutralButton(t("改用原方式","Use original login"),(d,w)->{
            credentials.selectDeviceKey(profile,credentials.revision(profile),null);
            stopPending(h);render();
        });
        if(saved)b.setPositiveButton(t("清除凭据","Clear credentials"),(d,w)->{
            clearCredentials(h);toast(t("已清除本机凭据","Saved credentials cleared"));render();
        });
        b.show();
    }
    private void hostMenu(JSONObject h){
        menu(title(h),new String[]{t("新建会话","New session"),t("编辑主机","Edit host"),t("登录凭据","Credentials"),getString(R.string.forget_action),t("删除主机","Delete host")},
            ()->start(h),()->edit(h),()->manageCredentials(h),()->action(json("action","forget","host",h.optString("host"),"port",h.optInt("port"))),()->removeHost(h));
    }
    private void removeHost(JSONObject h){
        if(records.stream().anyMatch(s->s.host==h)){toast(t("请先移除这台主机的会话记录","Remove the session records first"));return;}
        ask(t("删除主机","Delete host"),address(h),()->{clearCredentials(h);hosts.remove(h);save();home();});
    }
    private Spinner choices(String[] labels,int selected){
        Spinner s=new Spinner(this);
        s.setAdapter(new ArrayAdapter<>(this,android.R.layout.simple_spinner_dropdown_item,labels));
        s.setMinimumHeight(dp(48));s.setSelection(selected);return s;
    }
    void edit(JSONObject previous){
        JSONObject h=previous==null?json("id",id(),"port",22):previous;
        ScrollView scroll=new ScrollView(this);LinearLayout body=box(false);scroll.addView(body);
        body.setPadding(dp(18),dp(8),dp(18),dp(8));
        EditText host=input(t("地址","Hostname or IP"),h.optString("host"),InputType.TYPE_CLASS_TEXT|InputType.TYPE_TEXT_VARIATION_URI);
        EditText user=input(t("用户名","Username"),h.optString("user"),InputType.TYPE_CLASS_TEXT|InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        EditText port=input(t("端口","Port"),h.optString("port"),InputType.TYPE_CLASS_NUMBER);
        EditText name=input(t("显示名称（可选）","Name (optional)"),h.optString("name"),InputType.TYPE_CLASS_TEXT);
        String[] modes={ROBOTOU,"tmux","plain"};
        Spinner auth=choices(new String[]{t("密码","Password"),t("私钥文件","Private key file")},h.optBoolean("key")?1:0);
        Spinner mode=choices(new String[]{t("robotou · 断线保留","robotou · persistent"),t("tmux · 兼容","tmux · legacy"),t("普通 SSH · 临时","SSH · temporary")},Math.max(0,Arrays.asList(modes).indexOf(h.optString("mode"))));
        body.addView(host);body.addView(user);body.addView(port);body.addView(name);
        body.addView(text(t("认证方式","Authentication"),13,MUTE));body.addView(auth);
        body.addView(text(t("终端模式","Terminal mode"),13,MUTE));body.addView(mode);
        CheckBox install=new CheckBox(this);
        install.setText(R.string.auto_install);
        install.setChecked(mode.getSelectedItemPosition()==0 && h.optBoolean("autoInstall",true));
        body.addView(install);
        install.setOnCheckedChangeListener((b,checked)->{
            if(checked)mode.setSelection(0);
        });
        mode.setOnItemSelectedListener(new AdapterView.OnItemSelectedListener(){
            public void onItemSelected(AdapterView<?> parent,View view,int position,long id){
                if(position!=0)install.setChecked(false);
            }
            public void onNothingSelected(AdapterView<?> parent){}
        });
        CheckBox auto=new CheckBox(this);
        auto.setText(t("断线自动接回（需保存凭据，普通 SSH 除外）","Auto-resume with saved credentials (persistent sessions only)"));
        auto.setChecked(h.optBoolean("auto",true));
        body.addView(auto);
        int[] seconds={15,30,60,0};
        int choice=0;
        for(int i=0;i<seconds.length;i++)if(seconds[i]==h.optInt("keepAlive",15))choice=i;
        Spinner interval=choices(new String[]{"15 s","30 s","60 s",t("关闭","Off")},choice);
        body.addView(text(t("SSH 保活间隔 · 此主机全部连接","SSH keepalive · all connections to this host"),13,MUTE));
        body.addView(interval);
        if(credentials.usesDeviceKey(h.optString("id")))
            body.addView(text(t("本机密钥优先，原认证方式在「登录凭据」中恢复。","Device key takes priority. Restore the original login under Credentials."),13,MUTE));
        if(credentials.has(h.optString("id"))||credentials.hasDeviceKey(h.optString("id")))
            body.addView(text(t("更改地址、账号或认证方式会清除保存的凭据。","Changing address, user or authentication clears saved credentials."),13,MUTE));
        AlertDialog d=new AlertDialog.Builder(this).setTitle(previous==null?t("添加主机","Add host"):t("编辑主机","Edit host"))
            .setView(scroll).setNegativeButton(android.R.string.cancel,null).setPositiveButton(t("保存","Save"),null).create();
        d.show();
        Button commit=d.getButton(AlertDialog.BUTTON_POSITIVE);
        commit.setOnClickListener(v->{
            if(!d.isShowing())return;
            String endpoint=host.getText().toString().trim(),login=user.getText().toString().trim();
            String message=t("请检查输入","Check this value");
            try{SshConnection.endpoint(endpoint,22);}catch(IllegalArgumentException ex){host.setError(message);host.requestFocus();return;}
            if(login.isEmpty()||login.length()>128||login.matches(".*\\p{Cntrl}.*")){user.setError(message);user.requestFocus();return;}
            int p;
            try{p=Integer.parseInt(port.getText().toString());SshConnection.endpoint(endpoint,p);}
            catch(IllegalArgumentException ex){port.setError("1–65535");port.requestFocus();return;}
            if(records.stream().anyMatch(s->s.host==h)&&(!h.optString("host").equals(endpoint)||!h.optString("user").equals(login)||h.optInt("port")!=p)){
                host.setError(t("请另建主机，避免接错已有会话","Create a separate host for this account"));host.requestFocus();return;
            }
            JSONObject next=json("host",endpoint,"user",login,"port",p,"name",name.getText().toString().trim(),
                    "autoInstall",mode.getSelectedItemPosition()==0 && install.isChecked(),
                    "keepAlive",seconds[interval.getSelectedItemPosition()],"auto",auto.isChecked(),"mode",modes[mode.getSelectedItemPosition()],"key",auth.getSelectedItemPosition()==1);
            if(previous!=null && (!address(h).equals(address(next)) || h.optBoolean("key")!=next.optBoolean("key")))
                clearCredentials(h);
            if(!auto.isChecked())stopPending(h);
            try{for(Iterator<String> it=next.keys();it.hasNext();){String key=it.next();h.put(key,next.get(key));}}
            catch(JSONException bad){throw new IllegalArgumentException(bad);}
            if(previous==null)hosts.add(0,h);
            for(Tab tab:records)if(tab.host==h && connection(tab.id)!=null)
                connection(tab.id).keepAlive(h.optInt("keepAlive",15));
            commit.setEnabled(false);save();d.dismiss();home();
        });
        d.setOnKeyListener((dialog,code,e)->{
            if(e.isCtrlPressed()&&code==KeyEvent.KEYCODE_S){if(e.getAction()==KeyEvent.ACTION_DOWN&&e.getRepeatCount()==0)commit.performClick();return true;}
            if(code==KeyEvent.KEYCODE_ESCAPE){d.cancel();return true;}return false;
        });
        host.requestFocus();
    }

    private String stateLabel(Tab s){
        return switch(s.state){
            case "ending" -> t("正在关闭远端会话…","Shutting down remote session…");
            case "waiting" -> t("等待自动接回 ","Waiting to resume ")+(s.attempts+1)+"/5";
            case "exhausted" -> t("自动重试已停止","Automatic retries stopped");
            case "unlock" -> t("请在主机菜单清除凭据后重新登录","Clear credentials in the host menu and sign in");
            case "online" -> t("已连接","Connected");
            case "connecting","opening" -> t("正在连接…","Connecting…");
            case "installing" -> t("正在安装 robotou…","Installing robotou…");
            case "missing" -> t("原会话已结束，未新建终端","Session unavailable. No new shell started.");
            case "cancelled" -> t("已取消","Cancelled");
            case "changed" -> t("主机指纹变化，已阻止连接","Host key changed. Connection blocked.");
            case "untrusted" -> t("未信任主机","Host not trusted");
            case "authFailed" -> t("认证失败","Authentication failed");
            case "invalidKey" -> t("私钥或口令无效","Check key and passphrase");
            case "noTmux" -> t("主机上未安装 tmux","tmux unavailable");
            case "algorithm" -> t("没有兼容的 SSH 算法","No compatible SSH algorithm");
            case "installFailed" -> t("安装失败，请检查目录和工具","Check installation permissions and tools");
            case "probeFailed","unsupported" -> t("主机不支持自动安装或检测失败","Host setup unavailable");
            case "busy" -> t("连接数已达上限","Connection limit reached");
            default -> s.started&&s.persistent()?t("接回会话","Resume"):t("未连接","Disconnected");
        };
    }
    void start(JSONObject h){
        if(records.stream().filter(Tab::active).count()>=8){toast(t("最多同时连接 8 个会话","Up to 8 connections"));return;}
        Tab s=new Tab(h,id(),h.optString("mode",ROBOTOU));records.add(0,s);open(s);
    }
    private TerminalPane.Buffer createBuffer(Tab s){
        return new TerminalPane.Buffer(new TerminalPane.Listener(){
            public void write(byte[] bytes){if(s.state.equals("online"))sendBytes(s.id,bytes);}
            public void resize(int cols,int rows){
                if(s.active())action(json("action","size","id",s.id,"cols",cols,"rows",rows));
            }
            public void copy(){if(current==s)copyText(s);}
            public void paste(){if(current==s)requestPaste(s);}
            public void submit(String line){
                if(s.signals.command(line))signal(s,Signal.RUNNING);
            }
            public void choice(String line,String key){
                SshConnection ssh=connection(s.id);
                if(!matches(s,ssh))return;
                long serial=s.outputSerial;
                String caption=t("发送按键 ","Send key ")+key+"?";
                ask(caption,address(s.host)+"\n\n"+line.trim()+"\n\n"+
                    t("只发送此键，不回车。程序可能立即执行该选择。",
                            "Sends this key without Enter. The program may act immediately."),()->{
                    if(serial!=s.outputSerial||!matches(s,ssh)){
                        toast(t("终端已变化，未发送","Terminal changed. Nothing sent."));return;
                    }
                    pane.clearModifiers();pane.type(key);
                });
            }
            public void bell(){signal(s,Signal.ATTENTION);}
            public void interaction(){if(s.signal!=Signal.RUNNING)signal(s,Signal.NONE);}
            public void modifiersConsumed(){if(current==s)refreshModifiers();}
        });
    }
    private void copyText(Tab s){
        if(s.buffer==null)return;
        TextView view=text(s.buffer.text(),14,INK);
        view.setMaxLines(Integer.MAX_VALUE);view.setEllipsize(null);view.setTextIsSelectable(true);view.setTypeface(Typeface.MONOSPACE);
        ScrollView scroll=new ScrollView(this);scroll.addView(view);
        new AlertDialog.Builder(this).setTitle(t("长按选择文本","Hold to select text")).setView(scroll)
            .setNegativeButton(android.R.string.cancel,null).setPositiveButton(t("全部复制","Copy all"),(d,w)->{
                String data=view.getText().toString();
                if(data.length()>65536){toast(t("文本过长，请选择一部分","Select a smaller range"));return;}
                action(json("action","copy","data",data));
            }).show();
    }
    private void requestPaste(Tab s){
        if(!s.state.equals("online"))return;
        android.content.ClipData clip=getSystemService(android.content.ClipboardManager.class).getPrimaryClip();
        if(clip!=null)for(int i=0;i<clip.getItemCount();i++){
            android.net.Uri uri=clip.getItemAt(i).getUri();
            if(uri!=null && "content".equals(uri.getScheme())){files(s,uri);return;}
        }
        action(json("action","paste","id",s.id,"label",address(s.host)));
    }
    private void activate(Tab s){
        if(s.active())return;
        if(!s.automatic)s.attempts=0;
        s.resuming=s.started&&s.persistent();
        s.state="connecting";update();
        action(json("action","open","id",s.id,"profile",s.host.optString("id"),"automatic",s.automatic,"host",s.host.optString("host"),"port",s.host.optInt("port"),
                "user",s.host.optString("user"),"key",s.host.optBoolean("key"),"mode",s.mode,"remote",s.remote,
                "keepAlive",s.host.optInt("keepAlive",15),"autoInstall",s.host.optBoolean("autoInstall",true),
                "resume",s.resuming,"cols",s.buffer.cols(),"rows",s.buffer.rows()));
    }
    void open(Tab s){
        if(s.ending!=null){toast(stateLabel(s));return;}
        if(current==s&&s.active())return;
        if(current!=null&&current!=s)leave();
        else retirePane();
        s.unread=false;
        root.removeAllViews();
        listing=null;filter=null;current=s;
        LinearLayout page=box(false),bar=box(true),info=box(false);
        Button back=button("‹",this::home);back.setContentDescription(t("主机","Hosts"));back.setTextSize(28);bar.addView(back);
        heading=text(s.label(),16,INK);heading.setSingleLine();heading.setEllipsize(TextUtils.TruncateAt.MIDDLE);info.addView(heading);
        info.setFocusable(true);info.setOnClickListener(v->hostInfo(s));
        status=text("",12,MUTE);status.setSingleLine();info.addView(status);expand(bar,info);
        tabsButton=button(t("会话","Tabs"),this::switcher);bar.addView(tabsButton);bar.addView(button("•••",()->sessionMenu(s)));page.addView(bar);
        if(!s.active()||s.buffer==null)s.buffer=createBuffer(s);
        pane=new TerminalPane(this,s.buffer);
        pane.setContentDescription(t("远程终端","Remote terminal"));
        expand(page,pane);
        retry=button(t("重新连接","Reconnect"),()->{if(s.waiting()||s.automatic)stopRetry(s);else open(s);});page.addView(retry);
        keyboard=box(false);page.addView(keyboard);addKeyboard(keyboard,s);
        root.addView(page);
        if(!s.active())activate(s);else update();
        pane.requestFocus();
    }
    private Button character(String value){
        Button b=button(value,()->pane.type(value));
        b.setPadding(0,0,0,0);
        b.setSingleLine();
        printable.put(b,value);
        return b;
    }
    private void refreshModifiers(){
        ctrl.setSelected(pane.ctrl());shift.setSelected(pane.shift());
        ctrl.setTextColor(pane.ctrl()?GREEN:GOLD);
        shift.setTextColor(pane.shift()?GREEN:GOLD);
        for(Map.Entry<Button,String> item:printable.entrySet()){
            String value=item.getValue();
            item.getKey().setText(pane.shift()?TerminalPane.shifted(value):value);
        }
    }
    // DirectionPad routes taps through Button.performClick(), also used by accessibility.
    @android.annotation.SuppressLint("ClickableViewAccessibility")
    private void addKeyboard(LinearLayout page,Tab s){
        printable.clear();
        LinearLayout digits=box(true),row=box(true),keys=box(true);
        digits.setBackgroundColor(CARD);
        for(String digit:KeyOrder.load(store,true)){
            Button b=character(digit);
            b.setMinWidth(0);b.setMinimumWidth(0);b.setTextColor(INK);
            expand(digits,b);
        }
        Button ime=button("⌨",()->pane.performClick());
        ime.setContentDescription(t("打开键盘","Open keyboard"));
        ime.setTextSize(17);ime.setPadding(0,0,0,0);digits.addView(ime,dp(40),dp(48));
        page.addView(digits);
        HorizontalScrollView scroll=new HorizontalScrollView(this);
        int pos=0;
        for(String key:KeyOrder.load(store,false)){
            Button b=switch(key){
                case "Ctrl" -> ctrl=button(key,()->{pane.toggleCtrl();refreshModifiers();});
                case "Shift" -> shift=button(key,()->{pane.toggleShift();refreshModifiers();});
                case "Pad" -> {
                    String hint=t("拖动发送方向键，轻点选择方向","Drag to move or tap to choose an arrow");
                    Button pad=button("",()->new AlertDialog.Builder(this).setTitle(hint)
                        .setItems(DirectionPad.LABELS,(d,i)->{if(current==s)pane.key(DirectionPad.CODES[i],0);}).show());
                    pad.setContentDescription(hint);pad.setBackground(new DirectionIcon());
                    pad.setOnTouchListener(new DirectionPad(dp(18),code->pane.key(code,0)));
                    yield pad;
                }
                case "Esc" -> button(key,()->pane.key(KeyEvent.KEYCODE_ESCAPE,0));
                case "Tab" -> button(key,()->pane.key(KeyEvent.KEYCODE_TAB,0));
                case "Enter" -> button(key,()->pane.key(KeyEvent.KEYCODE_ENTER,0));
                case "PgUp" -> button(key,()->pane.key(KeyEvent.KEYCODE_PAGE_UP,0));
                case "PgDn" -> button(key,()->pane.key(KeyEvent.KEYCODE_PAGE_DOWN,0));
                case "^C" -> button(key,()->pane.type("\003"));
                case "Paste" -> button(KeyOrder.label(this,key),()->{pane.clearModifiers();requestPaste(s);});
                case "Copy" -> button(KeyOrder.label(this,key),()->{pane.clearModifiers();copyText(s);});
                case "Password" -> button(KeyOrder.label(this,key),()->terminalPassword(s));
                case "Files" -> button(KeyOrder.label(this,key),()->files(s,null));
                default -> character(key);
            };
            b.setPadding(dp(2),0,dp(2),0);b.setSingleLine();
            (pos++<4?row:keys).addView(b);
        }
        scroll.addView(keys);expand(row,scroll);page.addView(row);
        refreshModifiers();
    }
    private void arrange(){
        new KeyOrder(this,store,()->{
            if(keyboard!=null){keyboard.removeAllViews();addKeyboard(keyboard,current);pane.requestFocus();}
        });
    }
    private void switcher(){
        List<Tab> list=new ArrayList<>(records);
        String[] labels=new String[list.size()+2];
        labels[0]=t("＋ 新建连接","＋ New connection");
        labels[1]=t("主机列表","Hosts");
        for(int i=0;i<list.size();i++){
            Tab s=list.get(i);
            labels[i+2]=badge(s)+(s==current?"✓ ":s.unread?"● ":"")+s.label()+" · "+stateLabel(s)+"\n"+address(s.host);
        }
        new AlertDialog.Builder(this).setItems(labels,(d,i)->{
            if(i==0){
                String[] names=new String[hosts.size()+1];
                names[0]=t("＋ 添加主机","＋ Add host");
                for(int j=0;j<hosts.size();j++)names[j+1]=title(hosts.get(j))+"\n"+address(hosts.get(j));
                new AlertDialog.Builder(this).setItems(names,(x,j)->{if(j==0)edit(null);else start(hosts.get(j-1));}).show();
            }else if(i==1)home();
            else open(list.get(i-2));
        }).show();
    }
    void prompt(String label,String hint,String initial,java.util.function.Predicate<String> submit){
        EditText field=input(hint,initial,InputType.TYPE_CLASS_TEXT|InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        AlertDialog d=new AlertDialog.Builder(this).setTitle(label).setView(field)
                .setNegativeButton(android.R.string.cancel,null).setPositiveButton(t("保存","Save"),null).show();
        Button ok=d.getButton(AlertDialog.BUTTON_POSITIVE);
        ok.setOnClickListener(v->{
            if(!d.isShowing())return;
            if(submit.test(field.getText().toString())){ok.setEnabled(false);d.dismiss();}
            else{field.setError(t("请检查名称","Check the name"));field.requestFocus();}
        });
        d.setOnKeyListener((dialog,code,event)->{
            if(code==KeyEvent.KEYCODE_ESCAPE){d.cancel();return true;}
            if(!event.isCtrlPressed()||code!=KeyEvent.KEYCODE_S)return false;
            if(event.getAction()==KeyEvent.ACTION_DOWN&&event.getRepeatCount()==0)ok.performClick();
            return true;
        });
        field.requestFocus();field.selectAll();
    }
    private void rename(Tab s){
        prompt(t("重命名会话","Rename session"),t("留空恢复默认名称","Empty for default name"),s.alias,value->{
            if(value.length()>64||RemoteFiles.unsafe(value))return false;
            s.alias=value.trim();save();update();return true;
        });
    }
    boolean matches(Tab s,SshConnection ssh){
        return !isFinishing()&&!isDestroyed()&&current==s&&"online".equals(s.state)&&connection(s.id)==ssh&&trusted(ssh);
    }
    private void hostInfo(Tab s){
        if(current!=s)open(s);
        new HostInfo(this,s,connection(s.id),()->edit(s.host));
    }
    void files(Tab s,android.net.Uri clip){
        if(current!=s)open(s);
        SshConnection ssh=connection(s.id);
        if(!matches(s,ssh)){toast(t("请先连接主机","Connect first"));return;}
        pane.clearModifiers();
        if(browser!=null)browser.close();
        browser=new RemoteBrowser(this,s,ssh,clip);
    }
    @Override protected void onActivityResult(int request,int result,android.content.Intent data){
        super.onActivityResult(request,result,data);
        if(browser!=null)browser.result(request,result,data);
    }
    private String copyIdLabel(){return t("安装本机公钥 · ssh-copy-id","Install device key · ssh-copy-id");}
    private void confirmDeviceKey(Tab s){
        String profile=s.host.optString("id");
        SshConnection ssh=connection(s.id);
        if(!trusted(ssh)){toast(t("请重新连接并核对主机指纹","Reconnect and verify the host key"));return;}
        if(installingKeys.contains(profile)){toast(t("正在安装公钥…","Installing public key…"));return;}
        long version=credentials.revision(profile);
        String action=credentials.hasDeviceKey(profile)?t("复用此主机的本机密钥。","Reuse this host’s device key.")
                :t("在手机生成密钥对并加密保存私钥。","Generate a key pair and store the encrypted private key on this phone.");
        String target=address(s.host);
        ask(copyIdLabel(),target+"\n\n"+action+"\n"+t(
                "仅将公钥追加到此账号的 ~/.ssh/authorized_keys。验证登录成功后，此手机将优先用密钥登录。请保留备用登录方式。",
                "Append only the public key to this account’s ~/.ssh/authorized_keys. After a successful test login this phone will prefer the key. Keep a backup login."),()->{
            if(connection(s.id)!=ssh || !trusted(ssh) || version!=credentials.revision(profile)){
                toast(t("连接或凭据有变化，请重试","Connection or credentials changed. Try again."));return;
            }
            if(!installingKeys.add(profile))return;
            toast(t("正在安装并验证公钥…","Installing and testing the public key…"));
            String binding=CredentialStore.binding(s.host,profile,true);
            new Thread(()->{
                String fingerprint=null;
                byte[] key=null;
                try{
                    if(credentials.hasDeviceKey(profile)){
                        key=credentials.read("device."+profile,binding,true)[1];
                    }else{
                        key=DeviceIdentity.generate();
                        String sealed=CredentialStore.seal(binding,new byte[0],key);
                        if(!credentials.stageDeviceKey(profile,version,sealed))return;
                    }
                    if(credentials.revision(profile)==version && trusted(ssh))
                        fingerprint=DeviceIdentity.installAndVerify(ssh.onlineSession(),key);
                }catch(Exception failed){
                    // Never surface host output or key material in errors.
                }finally{
                    if(key!=null)Arrays.fill(key,(byte)0);
                    String verified=fingerprint;
                    runOnUiThread(()->{
                        installingKeys.remove(profile);
                        if(isFinishing()||isDestroyed())return;
                        boolean ok=verified!=null && connection(s.id)==ssh && trusted(ssh)
                                && credentials.selectDeviceKey(profile,version,verified);
                        String message=ok?t("密钥登录验证成功，下次将使用本机密钥。","Key login verified. Future logins will use the device key.")+"\n"+verified
                                :t("未能确认密钥登录，原登录方式不变。公钥可能已写入。检查远端权限和公钥认证设置后可重试。",
                                "Could not verify key login. Login settings are unchanged. The public key may be present. Check permissions and public key authentication, then retry.");
                        new AlertDialog.Builder(this).setTitle(target).setMessage(message)
                                .setPositiveButton(android.R.string.ok,null).show();
                    });
                }
            },"ssh-copy-id").start();
        });
    }
    private void scrolling(Tab s){
        if(current!=s)open(s);
        TerminalPane view=pane;
        String[] choices={t("自动 · 跟随远端程序","Auto · follow remote app"),
                t("本地历史 · 不发送按键","Local history · send no keys"),
                t("远端翻页 · PgUp / PgDn","Remote pages · PgUp / PgDn")};
        new AlertDialog.Builder(this).setTitle(t("对话滚动","Conversation scrolling"))
            .setSingleChoiceItems(choices,view.scrollMode().ordinal(),(d,i)->{
                if(pane==view)view.scrollMode(TerminalPane.ScrollMode.values()[i]);
                d.dismiss();
            })
            .setNeutralButton(t("本地最早","Oldest local"),(d,w)->{if(pane==view)view.jump(true);})
            .setPositiveButton(t("本地最新","Latest local"),(d,w)->{if(pane==view)view.jump(false);})
            .show();
    }
    private void terminalPassword(Tab s){
        if(current!=s)open(s);
        SshConnection ssh=connection(s.id);
        if(!matches(s,ssh)){toast(t("请先连接主机","Connect first"));return;}
        pane.clearModifiers();
        long serial=s.outputSerial;
        PasswordInput input=new PasswordInput(this,R.string.terminal_password);
        TextView note=text(t("请先确认远端正等待密码且未开启回显。仅发送密码，不自动回车，不保存。",
                "Check the remote prompt and that echo is off. Sends only the password, without Enter or saving."),14,MUTE);
        note.setMaxLines(6);input.addView(note,0);
        AlertDialog dialog=new AlertDialog.Builder(this).setTitle(getString(R.string.terminal_password)+" · "+s.label())
                .setMessage(address(s.host)).setView(input).setNegativeButton(android.R.string.cancel,null)
                .setPositiveButton(t("发送密码","Send password"),null).create();
        input.show(dialog);
        Button send=dialog.getButton(AlertDialog.BUTTON_POSITIVE);
        send.setOnClickListener(v->{
            if(!dialog.isShowing()||!send.isEnabled())return;
            CharSequence value=input.field.getText();
            if(value.length()==0||value.length()>4096||value.chars().anyMatch(Character::isISOControl)){
                input.field.setError(t("请输入单行密码","Enter a single-line password"));return;
            }
            send.setEnabled(false);
            if(serial==s.outputSerial&&matches(s,ssh)){
                signal(s,Signal.NONE);
                ssh.sendPassword(input.take());
            }
            else toast(t("终端已变化，未发送密码","Terminal changed. Password not sent."));
            dialog.dismiss();
        });
    }
    private String endLabel(){return t("关闭会话并移除","Shut down and remove");}
    private String remoteName(Tab s){return s.mode.equals("tmux")?"robotou-"+s.id:s.remote;}
    private void forgetRecord(Tab s){
        ask(t("仅移除记录","Remove record only"),s.label()+"\n"+address(s.host)+"\n"+
                t("只移除手机记录。远端会话和任务将继续运行。","Remove the phone shortcut. The remote session and tasks keep running."),()->{
            if(s.active())return;
            records.remove(s);s.buffer=null;save();if(current==s)home();else render();
        });
    }
    private void confirmEnd(Tab s){
        if(s.ending!=null||!records.contains(s))return;
        String state=s.state,name=remoteName(s);
        boolean live=state.equals("online");
        if(s.active()&&!live&&!s.waiting()){
            toast(t("请等待连接完成，或先断开连接","Wait for connection or disconnect first"));return;
        }
        if(!live&&(!s.started||!s.persistent())){forgetRecord(s);return;}
        SshConnection ssh=connection(s.id);
        String effect=s.persistent()?t("将结束此远端会话及其前台任务，并移除手机记录。其他连接到该会话的设备也会断开，未保存的内容可能丢失。",
                "End this remote session and its foreground tasks, then remove the phone record. Other clients of this session will disconnect. Unsaved work may be lost.")
            :t("关闭此 SSH 终端并移除记录。独立后台任务可能继续运行。",
                "Close this SSH terminal and remove its record. Detached jobs may keep running.");
        String identity=s.label()+"\n"+address(s.host)+"\n"+s.mode+"  "+name;
        if(!live)effect+="\n"+t("将登录主机执行关闭，不会新建终端。","Sign in to shut it down without opening a new terminal.");
        AlertDialog prompt=new AlertDialog.Builder(this).setTitle(endLabel()).setMessage(identity+"\n\n"+effect)
            .setNegativeButton(android.R.string.cancel,null).setPositiveButton(endLabel(),null).show();
        Button confirm=prompt.getButton(AlertDialog.BUTTON_POSITIVE);
        confirm.setOnClickListener(v->{
            if(!prompt.isShowing()||!confirm.isEnabled())return;
            confirm.setEnabled(false);prompt.dismiss();
            if(!records.contains(s)||!s.state.equals(state)||!remoteName(s).equals(name)
                    ||s.ending!=null||connection(s.id)!=ssh||(live&&!trusted(ssh))){
                toast(t("会话已变化，请重新核对","Session changed. Check it again."));return;
            }
            if(!s.persistent()){detach(s);return;}
            SessionShutdown target;
            try{target=new SessionShutdown(s.mode,s.id,s.remote);}
            catch(IllegalArgumentException invalid){toast(t("远端会话名无效","Invalid remote session name"));return;}
            cancelTimer(s);s.automatic=false;s.ending=target;s.state="ending";update();
            if(!live){
                action(json("action","open","id",s.id,"profile",s.host.optString("id"),
                        "host",s.host.optString("host"),"port",s.host.optInt("port"),
                        "user",s.host.optString("user"),"key",s.host.optBoolean("key"),
                        "mode",s.mode,"remote",s.remote,"resume",true,"autoInstall",false));
                return;
            }
            new Thread(()->{
                try{ssh.endSession(target);}
                catch(Exception failed){
                    runOnUiThread(()->{
                        if(!isDestroyed()&&s.ending==target&&connection(s.id)==ssh)
                            endFailed(s,trusted(ssh)?"online":"offline");
                    });
                }
            },"end-session").start();
        });
    }
    @Override protected SessionShutdown pendingShutdown(String id){
        Tab s=find(id);return s==null?null:s.ending;
    }
    private void endFailed(Tab s,String state){
        s.ending=null;s.state=state;update();
        if(!state.equals("cancelled"))
            toast(t("未能确认远端关闭，已保留记录","Shutdown unconfirmed. Record kept."));
    }
    private void finishEnd(Tab s){
        cancelTimer(s);s.ending=null;s.state="offline";s.buffer=null;
        records.remove(s);save();
        if(current==s)home();else update();
        toast(t("远端会话已关闭并移除","Remote session shut down and removed"));
    }
    private void sessionMenu(Tab s){
        if(s.ending!=null){toast(stateLabel(s));return;}
        String name=remoteName(s);
        String info=address(s.host)+(name.isEmpty()?"":"\n"+name);
        String rename=t("重命名会话","Rename session"),help=t("帮助","Help");
        if(s.active()&&!s.waiting()){
            String detach=t("断开连接","Disconnect");
            Runnable disconnect=()->ask(detach,
                s.persistent()?t("远端会话继续运行。","The remote session will keep running."):t("普通 SSH 任务可能结束。","Plain SSH tasks may stop."),
                ()->detach(s));
            String open=t("打开","Open");
            if("online".equals(s.state))
                menu(info,new String[]{open,rename,t("对话滚动","Conversation scrolling"),t("远程文件","Remote files"),t("主机信息","Host info"),
                    t("热键排序","Arrange keys"),getString(R.string.terminal_password),copyIdLabel(),detach,endLabel(),help},()->open(s),()->rename(s),()->scrolling(s),()->files(s,null),
                    ()->hostInfo(s),this::arrange,()->terminalPassword(s),()->confirmDeviceKey(s),disconnect,()->confirmEnd(s),this::help);
            else menu(info,new String[]{open,rename,detach,help},()->open(s),()->rename(s),disconnect,this::help);
        }else if(s.waiting()){
            menu(info,new String[]{t("停止重试","Stop retrying"),rename,endLabel(),help},
                    ()->stopRetry(s),()->rename(s),()->confirmEnd(s),this::help);
        }else{
            String forget=t("仅移除记录","Remove record only"),connect=t("连接","Connect");
            if(s.started&&s.persistent())
                menu(info,new String[]{connect,rename,endLabel(),forget,help},
                    ()->open(s),()->rename(s),()->confirmEnd(s),()->forgetRecord(s),this::help);
            else menu(info,new String[]{connect,rename,forget,help},()->open(s),()->rename(s),()->forgetRecord(s),this::help);
        }
    }
    void detach(Tab s){
        cancelTimer(s);s.automatic=false;
        action(json("action","detach","id",s.id));
        s.state="offline";s.buffer=null;
        if(!s.persistent()||!s.started)records.remove(s);
        if(current==s)home();else render();save();
    }
    private void update(){
        if(current==null){render();return;}
        heading.setText(current.label());
        String indicator="";
        for(Tab tab:records)if(tab!=current){
            if(tab.signal==Signal.ATTENTION&&!badge(tab).isEmpty()){indicator="⚠ ";break;}
            if(tab.signal==Signal.FAILED&&!badge(tab).isEmpty())indicator="✕ ";
            else if(tab.signal==Signal.DONE&&!badge(tab).isEmpty()&&!indicator.equals("✕ "))indicator="✓ ";
            else if(tab.unread&&indicator.isEmpty())indicator="● ";
        }
        String tabsLabel=indicator+t("会话","Tabs");
        tabsButton.setText(tabsLabel);
        String detail=badge(current)+(current.state.equals("online")?"● ":stateLabel(current)+" · ")+address(current.host);
        status.setText(detail);
        status.setTextColor(current.state.equals("online")?GREEN:MUTE);
        boolean pending=current.waiting()||current.automatic;
        retry.setVisibility(current.active()&&!pending?View.GONE:View.VISIBLE);
        retry.setText(pending?t("停止重试","Stop retrying"):current.started&&current.persistent()?t("接回会话","Resume"):t("重新连接","Reconnect"));
    }
    private Tab find(String id){for(Tab s:records)if(s.id.equals(id))return s;return null;}
    @Override protected void output(String id,byte[] data){
        Tab s=find(id);
        try{
            if(s!=null&&s.buffer!=null){
                s.outputSerial++;
                s.buffer.append(data);
                Signal next=s.signals.read(data);
                if(next!=Signal.NONE)signal(s,next);
                else if(s.signals.watching()&&s.signals.returned(s.buffer.cursorLine()))signal(s,Signal.DONE);
                if(s==current)pane.postInvalidateOnAnimation();
                else if(!s.unread){s.unread=true;update();}
            }
        }finally{consumed(id);}
    }
    @Override protected void post(String event,String id,String value){
        Tab s=find(id);
        switch(event){
            case "state" -> {
                if(s==null)return;
                if(s.ending!=null){
                    if(value.equals("ended"))finishEnd(s);
                    else if(!value.equals("connecting"))endFailed(s,value);
                    return;
                }
                onConnectionState(s,value);
                if(s==current&&!value.equals("online")&&browser!=null)browser.close();
                if(value.equals("opening")||value.equals("online")){
                    if(!s.started){s.started=true;save();}
                    if(value.equals("online")&&s.buffer!=null){
                        action(json("action","size","id",id,"cols",s.buffer.cols(),"rows",s.buffer.rows()));
                        if(current==s)pane.requestFocus();
                    }
                }
                // A temporarily unavailable tmux must not turn an existing
                // session shortcut into a request to create a new shell.
                if(value.equals("noTmux")&&!s.resuming){s.started=false;save();}
                if((!s.active()||s.waiting())&&s!=current)s.buffer=null;
                update();
            }
            case "selected" -> {
                if(s==null)return;
                s.remote=value;s.started=true;
                records.removeIf(other->other!=s&&other!=current&&!other.active()&&other.host==s.host&&value.equals(other.remote));
                save();update();
            }
            case "paste" -> {if(s!=null&&s==current&&s.buffer!=null)s.buffer.paste(value);}
            case "saveFailed" -> toast(t("已连接，但凭据未保存","Connected, but credentials were not saved"));
            case "emptyClip" -> toast(t("剪贴板没有文本","Clipboard is empty"));
            case "largeClip" -> toast(t("粘贴内容过长","Clipboard text too large"));
            case "forgot" -> toast(t("已忘记主机指纹","Trusted key removed"));
        }
    }
    private void help(){
        String body=t("主机页：n 新建，Enter 打开，Ctrl+F / Alt+N 搜索，F2 编辑，Delete 删除。Ctrl+S 保存。Alt+A 操作，Alt+K 帮助。\n\n会话列表按 F2 重命名，Delete 确认关闭远端会话并移除记录。断开连接可保留远端 robotou 和 tmux 会话。点终端标题查看主机状态，点会话切换或新增连接。齿轮菜单可排序热键、检查更新、设置状态图标和振动。⚠ 提醒查看，✓ 完成，✕ 异常结束。远程文件支持 n 新建目录、F5 刷新、F2 重命名、Delete 删除。粘贴文件先选目录，上传后可粘贴路径。\n\n点 Ctrl 或 Shift 对下一键生效。拖动方向键 连续移动，轻点选择方向。数字行随 Shift 切换符号。在线会话菜单可安装本机公钥。默认自动安装缺失的服务端并进入 robotou。编辑主机可关闭自动安装。\n\n点 ⌨ 打开键盘，支持中文选词。远端支持鼠标时可直接点按钮。纯文本选项带编号或快捷键时，点选并确认发送。密码提示时可用「终端密码」遮挡输入，发送后自行回车。下拉查看更早对话，上推回到后续内容。全屏程序优先用滚轮，否则翻页。「••• → 对话滚动」可切换本地历史或远端翻页，PgUp/PgDn 直接发给远端。双指缩放，长按选择文本。Ctrl+Shift+C/V 复制或粘贴。返回键离开终端但不断开连接。\n\n勾选保存后，应用在前台最多自动接回 5 次。主机菜单可清除凭据。使用 robotou 时可重新登录接回。普通 SSH 无法保留。远端重启或退出 Shell 后会话可能结束。",
            "Hosts · n new, Enter open, Ctrl+F / Alt+N search, F2 edit, Delete remove. Ctrl+S saves. Alt+A actions, Alt+K help.\n\nIn the session list, F2 renames and Delete asks to shut down and remove. Disconnect keeps robotou and tmux sessions running. Tap the title for host info or Tabs to switch or connect. Use settings for key order, updates and vibration. ⚠ attention, ✓ done, ✕ failed. Remote files · n creates a folder, F5 refreshes, F2 renames, Delete removes. Choose a folder before uploading clipboard files. Tap to paste the path afterward.\n\nCtrl and Shift apply to the next key. Drag the pad to move or tap to choose a direction. Shift switches digits to symbols. Install a device key from the online session menu. By default SSH installs robotou if missing and opens a robotou session. Edit a host to disable automatic installation.\n\nTap ⌨ for the keyboard and Chinese input. Tap mouse-enabled buttons directly. Confirm printed shortcuts for text prompts. Terminal password masks input and sends without Enter. Drag down for older messages or up for newer ones. Full-screen apps use wheel events or page keys. Choose local history or remote paging in Conversation scrolling. PgUp/PgDn go to the host. Pinch to zoom, hold for selection. Ctrl+Shift+C/V copies or pastes. Back keeps the connection open.\n\nSaved credentials allow up to 5 foreground reconnects. Clear them from the host menu. Sign in again to resume robotou sessions. Plain SSH is temporary. Server restarts and shell exit can end sessions.");
        new AlertDialog.Builder(this).setTitle("robotou · "+BuildConfig.VERSION_NAME).setMessage(body).setPositiveButton(android.R.string.ok,null).show();
    }
    @Override public boolean dispatchKeyEvent(KeyEvent e){
        if(e.getAction()==KeyEvent.ACTION_DOWN && e.getRepeatCount()==0){
            int code=e.getKeyCode();
            if(e.isAltPressed()&&code==KeyEvent.KEYCODE_K){help();return true;}
            if(e.isAltPressed()&&code==KeyEvent.KEYCODE_A){
                Object focused=getCurrentFocus()==null?null:getCurrentFocus().getTag();
                if(current!=null)sessionMenu(current);
                else if(focused instanceof Tab s)sessionMenu(s);
                else if(focused instanceof JSONObject h)hostMenu(h);
                else if(!hosts.isEmpty())hostMenu(hosts.get(0));
                else edit(null);
                return true;
            }
            if(current==null){
                if(code==KeyEvent.KEYCODE_ESCAPE){onBackPressed();return true;}
                if((e.isAltPressed()&&code==KeyEvent.KEYCODE_N)||(e.isCtrlPressed()&&code==KeyEvent.KEYCODE_F)){
                    filter.requestFocus();return true;
                }
                if(!filter.hasFocus()&&code==KeyEvent.KEYCODE_N&&!e.isCtrlPressed()&&!e.isAltPressed()){edit(null);return true;}
                if(!filter.hasFocus()&&getCurrentFocus()!=null&&getCurrentFocus().getTag() instanceof Tab s){
                    if(code==KeyEvent.KEYCODE_F2){rename(s);return true;}
                    if(code==KeyEvent.KEYCODE_FORWARD_DEL){confirmEnd(s);return true;}
                }
                if(!filter.hasFocus()&&getCurrentFocus()!=null&&getCurrentFocus().getTag() instanceof JSONObject h){
                    if(code==KeyEvent.KEYCODE_F2){edit(h);return true;}
                    if(code==KeyEvent.KEYCODE_FORWARD_DEL){removeHost(h);return true;}
                }
            }
        }
        return super.dispatchKeyEvent(e);
    }
    @Override public void onBackPressed(){
        if(current!=null)home();
        else if(filter.length()>0)filter.setText("");
        else moveTaskToBack(true);
    }
}
