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

public final class NativeActivity extends SshActivity {
    static final int BG=0xff10151b, CARD=0xff1b232d, INK=0xffeef3f8, MUTE=0xffa7bacb,
            GOLD=0xffffad70, GREEN=0xff7de1bf;
    static final String ROBOTOU="robotou";
    static final class Tab {
        final String id,mode;
        final JSONObject host;
        String remote="",state="offline";
        boolean started,automatic,resuming;
        int attempts;
        long since;
        Runnable timer;
        boolean waiting(){return "waiting".equals(state);}
        TerminalPane.Buffer buffer;
        Tab(JSONObject h,String id,String mode){host=h;this.id=id;this.mode=mode;}
        boolean active(){return switch(state){case "waiting","connecting","installing","opening","online" -> true;default -> false;};}
        boolean persistent(){return !mode.equals("plain");}
        String label(){return title(host)+"  ·  "+(remote.isEmpty()?id.substring(27):remote.startsWith("robotou-phone-")?remote.substring(remote.length()-5):remote);}
    }
    private final List<JSONObject> hosts=new ArrayList<>();
    private final List<Tab> records=new ArrayList<>();
    private SharedPreferences store;
    private FrameLayout root;
    private LinearLayout listing;
    private EditText filter;
    private TextView status;
    private Button retry,ctrl,shift;
    private final Map<Button,String> printable=new LinkedHashMap<>();
    private boolean cn;
    private final Set<String> installingKeys=new HashSet<>();
    Tab current;
    TerminalPane pane;

    private String t(String zh,String en){return cn?zh:en;}
    private int dp(int v){return Math.round(v*getResources().getDisplayMetrics().density);}
    private static String id(){return UUID.randomUUID().toString().replace("-","");}
    private static String title(JSONObject h){return h.optString("name").isEmpty()?h.optString("host"):h.optString("name");}
    private static String address(JSONObject h){return h.optString("user")+"@"+h.optString("host")+":"+h.optInt("port");}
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
                    tab.remote=item.optString("remote");tab.started=true;records.add(tab);break;
                }
            }
        }catch(JSONException bad){toast(t("主机记录无法读取","Could not read saved hosts"));}
        home();
        if(Build.VERSION.SDK_INT>=33)getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                android.window.OnBackInvokedDispatcher.PRIORITY_DEFAULT,this::onBackPressed);
    }
    private void save(){
        JSONArray sessions=new JSONArray();
        for(Tab s:records)if(s.started&&s.persistent())sessions.put(json("id",s.id,"host",s.host.optString("id"),"mode",s.mode,"remote",s.remote));
        store.edit().putString("data",json("hosts",new JSONArray(hosts),"records",sessions).toString()).apply();
    }
    private LinearLayout box(boolean horizontal){
        LinearLayout l=new LinearLayout(this);
        l.setOrientation(horizontal?LinearLayout.HORIZONTAL:LinearLayout.VERTICAL);
        if(horizontal)l.setGravity(Gravity.CENTER_VERTICAL);
        return l;
    }
    private void expand(LinearLayout box,View v){
        boolean row=box.getOrientation()==LinearLayout.HORIZONTAL;
        box.addView(v,new LinearLayout.LayoutParams(row?0:MATCH_PARENT,row?WRAP_CONTENT:0,1));
    }
    private TextView text(String s,int size,int color){
        TextView v=new TextView(this);
        v.setText(s);v.setTextSize(size);v.setTextColor(color);
        v.setPadding(dp(8),dp(5),dp(8),dp(5));
        v.setMaxLines(2);v.setEllipsize(TextUtils.TruncateAt.END);
        return v;
    }
    private GradientDrawable fill(int color){
        GradientDrawable d=new GradientDrawable();d.setColor(color);d.setCornerRadius(dp(12));return d;
    }
    private Button button(String label,Runnable click){
        Button b=new Button(this,null,android.R.attr.borderlessButtonStyle);
        b.setAllCaps(false);b.setText(label);b.setTextColor(GOLD);b.setTextSize(15);
        b.setMinWidth(dp(48));b.setMinimumWidth(dp(48));b.setMinimumHeight(dp(48));b.setPadding(dp(10),0,dp(10),0);
        b.setOnClickListener(v->click.run());return b;
    }
    private void toast(String s){Toast.makeText(this,s,Toast.LENGTH_SHORT).show();}
    private void ask(String title,String note,Runnable yes){
        new AlertDialog.Builder(this).setTitle(title).setMessage(note).setNegativeButton(android.R.string.cancel,null)
                .setPositiveButton(android.R.string.ok,(d,w)->yes.run()).show();
    }
    private void menu(String title,String[] labels,Runnable... steps){
        new AlertDialog.Builder(this).setTitle(title).setItems(labels,(d,i)->steps[i].run()).show();
    }
    private EditText input(String hint,String value,int kind){
        EditText f=new EditText(this);
        f.setHint(hint);f.setInputType(kind);f.setSingleLine();f.setText(value);f.setTextSize(16);
        f.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);f.setMinHeight(dp(48));return f;
    }
    private void hideKeyboard(){
        getSystemService(InputMethodManager.class).hideSoftInputFromWindow(root.getWindowToken(),0);
    }
    private void leave(){
        if(current!=null&&(!current.active()||current.waiting())){
            current.buffer=null;
            if(!current.started||!current.persistent())records.remove(current);
        }
        current=null;pane=null;ctrl=shift=null;printable.clear();retry=null;status=null;
        root.removeAllViews();
    }
    void home(){
        hideKeyboard();leave();
        LinearLayout body=box(false),header=box(true);
        body.setPadding(dp(12),dp(10),dp(12),0);
        TextView brand=text("robotou",23,INK);brand.setTypeface(Typeface.MONOSPACE,Typeface.BOLD);
        expand(header,brand);
        header.addView(button("?",this::help));
        Button add=button(t("＋ 主机","＋ Host"),()->edit(null));
        add.setBackground(fill(GOLD));add.setTextColor(BG);
        header.addView(add);
        body.addView(header);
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
            row(s,s.label(),stateLabel(s)+" · "+address(s.host),s.state.equals("online"),()->open(s),()->sessionMenu(s));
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
    private void onConnectionState(Tab s,String value){
        boolean established="online".equals(s.state);
        s.state=value;
        if("online".equals(value)){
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
                    "auto",auto.isChecked(),"mode",modes[mode.getSelectedItemPosition()],"key",auth.getSelectedItemPosition()==1);
            if(previous!=null && (!address(h).equals(address(next)) || h.optBoolean("key")!=next.optBoolean("key")))
                clearCredentials(h);
            if(!auto.isChecked())stopPending(h);
            try{for(Iterator<String> it=next.keys();it.hasNext();){String key=it.next();h.put(key,next.get(key));}}
            catch(JSONException bad){throw new IllegalArgumentException(bad);}
            if(previous==null)hosts.add(0,h);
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
        if(s.state.equals("online"))action(json("action","paste","id",s.id,"label",address(s.host)));
    }
    private void activate(Tab s){
        if(s.active())return;
        if(!s.automatic)s.attempts=0;
        s.resuming=s.started&&s.persistent();
        s.state="connecting";update();
        action(json("action","open","id",s.id,"profile",s.host.optString("id"),"automatic",s.automatic,"host",s.host.optString("host"),"port",s.host.optInt("port"),
                "user",s.host.optString("user"),"key",s.host.optBoolean("key"),"mode",s.mode,"remote",s.remote,
                "autoInstall",s.host.optBoolean("autoInstall",true),
                "resume",s.resuming,"cols",s.buffer.cols(),"rows",s.buffer.rows()));
    }
    void open(Tab s){
        if(current==s&&s.active())return;
        if(current!=null&&current!=s)leave();
        root.removeAllViews();
        listing=null;filter=null;current=s;
        LinearLayout page=box(false),bar=box(true),info=box(false);
        Button back=button("‹",this::home);back.setContentDescription(t("主机","Hosts"));back.setTextSize(28);bar.addView(back);
        info.addView(text(title(s.host),16,INK));status=text("",12,MUTE);info.addView(status);expand(bar,info);
        bar.addView(button(t("会话","Tabs"),this::switcher));bar.addView(button("•••",()->sessionMenu(s)));page.addView(bar);
        if(!s.active()||s.buffer==null)s.buffer=createBuffer(s);
        pane=new TerminalPane(this,s.buffer);
        pane.setContentDescription(t("远程终端","Remote terminal"));
        expand(page,pane);
        retry=button(t("重新连接","Reconnect"),()->{if(s.waiting()||s.automatic)stopRetry(s);else open(s);});page.addView(retry);
        addKeyboard(page,s);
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
        for(char digit:"1234567890".toCharArray()){
            Button b=character(String.valueOf(digit));
            b.setMinWidth(0);b.setMinimumWidth(0);b.setTextColor(INK);
            expand(digits,b);
        }
        page.addView(digits);
        ctrl=button("Ctrl",()->{pane.toggleCtrl();refreshModifiers();});
        shift=button("Shift",()->{pane.toggleShift();refreshModifiers();});
        String directions=t("拖动发送方向键，轻点选择方向","Drag to move or tap to choose an arrow");
        Button pad=button("↕↔",()->new AlertDialog.Builder(this).setTitle(directions)
                .setItems(DirectionPad.LABELS,(d,i)->{if(current==s)pane.key(DirectionPad.CODES[i],0);}).show());
        pad.setContentDescription(directions);
        pad.setBackground(fill(CARD));
        pad.setOnTouchListener(new DirectionPad(dp(18),code->pane.key(code,0)));
        for(Button b:new Button[]{button("Esc",()->pane.key(KeyEvent.KEYCODE_ESCAPE,0)),ctrl,shift,pad}){
            b.setPadding(dp(4),0,dp(4),0);row.addView(b);
        }
        HorizontalScrollView scroll=new HorizontalScrollView(this);
        Button tab=button("Tab",()->pane.key(KeyEvent.KEYCODE_TAB,0));
        tab.setPadding(dp(4),0,dp(4),0);keys.addView(tab);
        for(String key:new String[]{".","/","-",":","|","~"})
            keys.addView(character(key));
        keys.addView(button("^C",()->pane.type("\003")));
        keys.addView(button(t("粘贴","Paste"),()->{pane.clearModifiers();requestPaste(s);}));
        keys.addView(button(t("复制","Copy"),()->{pane.clearModifiers();copyText(s);}));
        for(String key:new String[]{"_","=","@","\\",",",";","'","\"","[","]"})
            keys.addView(character(key));
        scroll.addView(keys);expand(row,scroll);page.addView(row);
    }
    private void switcher(){
        List<Tab> list=new ArrayList<>(records);
        String[] labels=new String[list.size()+1];labels[0]=t("主机列表","Hosts");
        for(int i=0;i<list.size();i++)labels[i+1]=list.get(i).label()+" · "+stateLabel(list.get(i));
        new AlertDialog.Builder(this).setItems(labels,(d,i)->{if(i==0)home();else open(list.get(i-1));}).show();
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
    private void sessionMenu(Tab s){
        String name=s.remote.isEmpty()&&s.mode.equals("tmux")?"robotou-"+s.id:s.remote;
        String info=address(s.host)+(name.isEmpty()?"":"\n"+name);
        if(s.active()){
            String detach=t("断开连接","Disconnect");
            Runnable disconnect=()->ask(detach,
                s.persistent()?t("远端会话继续运行。","The remote session will keep running."):t("普通 SSH 任务可能结束。","Plain SSH tasks may stop."),
                ()->detach(s));
            String open=t("打开","Open"),help=t("帮助","Help");
            if("online".equals(s.state))
                menu(info,new String[]{open,copyIdLabel(),detach,help},()->open(s),()->confirmDeviceKey(s),disconnect,this::help);
            else menu(info,new String[]{open,detach,help},()->open(s),disconnect,this::help);
        }else{
            String forget=t("移除记录","Remove record");
            menu(info,new String[]{t("连接","Connect"),forget,t("帮助","Help")},()->open(s),()->ask(forget,
                t("仅移除手机记录，不关闭远端终端。","Only the local record will be removed.")+"\n"+name,()->{
                    if(s.active())return;
                    records.remove(s);s.buffer=null;save();if(current==s)home();else render();
                }),this::help);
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
        status.setText(stateLabel(current));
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
                s.buffer.append(data);
                if(s==current)pane.postInvalidateOnAnimation();
            }
        }finally{consumed(id);}
    }
    @Override protected void post(String event,String id,String value){
        Tab s=find(id);
        switch(event){
            case "state" -> {
                if(s==null)return;
                onConnectionState(s,value);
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
                if(current==null||current==s)update();
            }
            case "selected" -> {
                if(s==null)return;
                s.remote=value;s.started=true;
                records.removeIf(other->other!=s&&other!=current&&!other.active()&&other.host==s.host&&value.equals(other.remote));
                save();if(current==null)render();
            }
            case "paste" -> {if(s!=null&&s==current&&s.buffer!=null)s.buffer.paste(value);}
            case "saveFailed" -> toast(t("已连接，但凭据未保存","Connected, but credentials were not saved"));
            case "emptyClip" -> toast(t("剪贴板没有文本","Clipboard is empty"));
            case "largeClip" -> toast(t("粘贴内容过长","Clipboard text too large"));
            case "forgot" -> toast(t("已忘记主机指纹","Trusted key removed"));
        }
    }
    private void help(){
        String body=t("主机页：n 新建，Enter 打开，Ctrl+F / Alt+N 搜索，F2 编辑，Delete 删除。Ctrl+S 保存。Alt+A 操作，Alt+K 帮助。\n\n点 Ctrl 或 Shift 对下一键生效。拖动 ↕↔ 连续移动，轻点选择方向。数字行随 Shift 切换符号。在线会话菜单可安装本机公钥。默认自动安装缺失的服务端并进入 robotou。编辑主机可关闭自动安装。\n\n轻点终端打开键盘，滑动查看历史，双指缩放，长按选择文本。Ctrl+Shift+C/V 复制或粘贴。返回键离开终端但不断开连接。\n\n勾选保存后，应用在前台最多自动接回 5 次。主机菜单可清除凭据。使用 robotou 时可重新登录接回。普通 SSH 无法保留。远端重启或退出 Shell 后会话可能结束。",
            "Hosts · n new, Enter open, Ctrl+F / Alt+N search, F2 edit, Delete remove. Ctrl+S saves. Alt+A actions, Alt+K help.\n\nCtrl and Shift apply to the next key. Drag ↕↔ to move or tap to choose a direction. Shift switches digits to symbols. Install a device key from the online session menu. By default SSH installs robotou if missing and opens a robotou session. Edit a host to disable automatic installation.\n\nTap for keyboard, scroll for history, pinch to zoom, hold for selection. Ctrl+Shift+C/V copies or pastes. Back keeps the connection open.\n\nSaved credentials allow up to 5 foreground reconnects. Clear them from the host menu. Sign in again to resume robotou sessions. Plain SSH is temporary. Server restarts and shell exit can end sessions.");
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
