package io.github.robotou.ssh;

import android.app.AlertDialog;
import android.content.SharedPreferences;
import android.view.KeyEvent;
import android.view.View;
import android.widget.*;
import java.util.*;
import static io.github.robotou.ssh.NativeActivity.*;

/** Stable IDs keep saved positions independent of language and Shift state. */
final class KeyOrder {
    static final String DIGITS="1 2 3 4 5 6 7 8 9 0";
    static final String KEYS="Esc Ctrl Shift Pad Tab . / Enter PgUp PgDn - : | ~ ^C Paste Copy _ = @ \\ , ; ' \" [ ] Files Password";
    static List<String> restore(String defaults,String saved){
        Set<String> allowed=new LinkedHashSet<>(Arrays.asList(defaults.split(" ")));
        List<String> result=new ArrayList<>();
        for(String key:saved.split(" "))if(allowed.remove(key))result.add(key);
        result.addAll(allowed);
        return result;
    }
    static List<String> load(SharedPreferences prefs,boolean digits){
        return restore(digits?DIGITS:KEYS,prefs.getString(digits?"digits":"keys",""));
    }
    static String label(NativeActivity a,String key){
        return switch(key){
            case "Pad" -> a.t("方向","Pad");
            case "Paste" -> a.t("粘贴","Paste");
            case "Copy" -> a.t("复制","Copy");
            case "Password" -> a.t("密码","Pwd");
            case "Files" -> a.t("文件","Files");
            default -> key;
        };
    }

    private final NativeActivity a;
    private final List<String> digits,keys;
    private final LinearLayout grid;
    private int selected=-1;
    private List<String> group;
    KeyOrder(NativeActivity activity,SharedPreferences prefs,Runnable refresh){
        a=activity;
        digits=load(prefs,true);keys=load(prefs,false);
        grid=a.box(false);
        ScrollView scroll=new ScrollView(a);scroll.addView(grid);
        AlertDialog dialog=new AlertDialog.Builder(a).setTitle(a.t("热键排序","Arrange keys"))
                .setView(scroll).setNegativeButton(android.R.string.cancel,null)
                .setNeutralButton(a.t("重置","Reset"),null)
                .setPositiveButton(a.t("保存","Save"),(d,w)->{
                    prefs.edit().putString("keys",String.join(" ",keys))
                            .putString("digits",String.join(" ",digits)).apply();
                    refresh.run();
                }).show();
        dialog.getButton(AlertDialog.BUTTON_NEUTRAL).setOnClickListener(v->{
            keys.clear();keys.addAll(restore(KEYS,""));
            digits.clear();digits.addAll(restore(DIGITS,""));
            selected=-1;draw();
        });
        dialog.setOnKeyListener((d,code,event)->{
            if(code==KeyEvent.KEYCODE_ESCAPE){dialog.cancel();return true;}
            if(code!=KeyEvent.KEYCODE_S || !event.isCtrlPressed())return false;
            if(event.getAction()==KeyEvent.ACTION_DOWN && event.getRepeatCount()==0)
                dialog.getButton(AlertDialog.BUTTON_POSITIVE).performClick();
            return true;
        });
        draw();
    }
    private void draw(){
        grid.removeAllViews();
        TextView description=a.text(a.t("先选按键，再点同组目标位置。前四个热键固定显示。",
                "Pick a key, then its new place in the same group. The first four shortcuts stay visible."),14,MUTE);
        description.setMaxLines(5);grid.addView(description);
        section(a.t("热键","Shortcuts"),keys);
        section(a.t("数字行","Numbers"),digits);
    }
    private void section(String title,List<String> items){
        grid.addView(a.text(title,13,GREEN));
        for(int i=0;i<items.size();i+=5){
            LinearLayout row=a.box(true);grid.addView(row);
            for(int j=i;j<i+5 && j<items.size();j++){
                int index=j;
                Button key=a.button(label(a,items.get(j)),()->{
                    if(selected>=0 && group==items){
                        items.add(index,items.remove(selected));selected=-1;
                    }else{group=items;selected=index;}
                    draw();
                    View moved=grid.findViewWithTag(title+index);
                    if(moved!=null&&!moved.isInTouchMode())moved.requestFocus();
                });
                key.setTag(title+index);
                key.setPadding(0,0,0,0);key.setMinWidth(0);key.setMinimumWidth(0);
                key.setTextSize(13);key.setSelected(group==items && selected==j);
                if(key.isSelected()){key.setBackground(a.fill(GREEN));key.setTextColor(BG);}
                else key.setTextColor(items==keys && index<4?GOLD:INK);
                a.expand(row,key);
            }
        }
    }
}
