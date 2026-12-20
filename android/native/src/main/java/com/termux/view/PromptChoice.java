package com.termux.view;

import com.termux.terminal.WcWidth;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/** Only offer a key that was visibly printed. The user must confirm before sending. */
final class PromptChoice {
    private static final Pattern PREFIX=Pattern.compile(
            "(?:^\\s*[>❯›▶→]?\\s*|\\s+)(?:([1-9])[.)、]|\\[([1-9yYnN])\\]|\\(([1-9yYnN])\\))\\s+(?=\\S)");
    private static final Pattern PAIR=Pattern.compile("(?i)[\\[(]([yn])/([yn])[\\])]");
    private static final Pattern OPTION=Pattern.compile(
            "(?i)(?:yes|no|allow|deny|cancel|是|否|允许|拒绝|取消)\\s*[\\[(]([yn1-9])[\\])]");

    static String key(String line,int column){
        int index=-1;
        for(int offset=0,x=0;offset<line.length();){
            int cp=line.codePointAt(offset);
            x+=Math.max(0,WcWidth.width(cp));
            if(column<x){index=offset;break;}
            offset+=Character.charCount(cp);
        }
        if(index<0||Character.isWhitespace(line.charAt(index)))return null;
        Matcher pair=PAIR.matcher(line);
        while(pair.find()){
            for(int group=1;group<=2;group++)
                if(index==pair.start(group))return pair.group(group).toLowerCase(java.util.Locale.ROOT);
        }
        Matcher option=OPTION.matcher(line);
        while(option.find())if(index>=option.start()&&index<option.end())
            return option.group(1).toLowerCase(java.util.Locale.ROOT);
        Matcher prefix=PREFIX.matcher(line);
        if(!prefix.lookingAt())return null;
        String shortcut=null;
        do{
            if(index<prefix.start())break;
            for(int i=1;i<=prefix.groupCount();i++)
                if(prefix.group(i)!=null)shortcut=prefix.group(i).toLowerCase(java.util.Locale.ROOT);
        }while(prefix.find());
        return shortcut;
    }
}
