package io.github.robotou.ssh;

import java.util.regex.Pattern;

/** Bounded streaming recognizer. No remote message body is displayed or retained. */
final class TerminalSignals {
    enum Signal { NONE, ATTENTION, DONE, FAILED, RUNNING }
    private static final Pattern CONFIRM=Pattern.compile(
            "(?i)(?:\\[|\\()(?:y/n|yes/no|y/N/\\?|yes/no/\\[fingerprint])(?:\\]|\\))\\s*[:?]?\\s*$");
    private final StringBuilder osc=new StringBuilder(),tail=new StringBuilder();
    private enum State { TEXT, ESC, CSI, OSC, END }
    private State state=State.TEXT;
    // Fallback for common interactive shells without OSC 133. Match only the
    // original prompt after local Enter. Do not retain the command or output.
    private static final Pattern SHELL=Pattern.compile("^([^\\r\\n]{0,96}?[#$%❯])\\s+\\S.*$");
    private String prompt;
    boolean command(String line){
        java.util.regex.Matcher match=SHELL.matcher(line);
        if(!match.matches())return false;
        prompt=match.group(1);
        return true;
    }
    boolean watching(){return prompt!=null;}
    boolean returned(String line){
        if(!line.equals(prompt))return false;
        prompt=null;return true;
    }
    private Signal marker(){
        String value=osc.toString();
        if(value.equals("133;C")||value.equals("633;C"))return Signal.RUNNING;
        if(value.matches("(133|633);D(;[0-9]+)?"))
            return value.endsWith(";D")||value.endsWith(";0")?Signal.DONE:Signal.FAILED;
        if(value.startsWith("9;")&&!value.startsWith("9;4;")||value.startsWith("777;notify;"))return Signal.ATTENTION;
        return Signal.NONE;
    }
    Signal read(byte[] bytes){
        Signal signal=Signal.NONE;
        for(byte b:bytes){
            char ch=(char)(b&255);
            switch(state){
                case TEXT -> {
                    if(ch==27)state=State.ESC;
                    else if(ch=='\n'||ch=='\r')tail.setLength(0);
                    else if(ch>=32&&ch<127){
                        if(tail.length()==64)tail.delete(0,32);
                        tail.append(ch);
                    }
                }
                case ESC -> {
                    if(ch==']'){state=State.OSC;osc.setLength(0);}
                    else state=ch=='['?State.CSI:State.TEXT;
                }
                case CSI -> {if(ch>=64&&ch<=126)state=State.TEXT;}
                case OSC, END -> {
                    if(ch==7||(state==State.END&&ch=='\\')){
                        Signal next=marker();
                        if(next!=Signal.NONE){
                            if(next!=Signal.ATTENTION)prompt=null;
                            signal=next;tail.setLength(0);
                        }
                        state=State.TEXT;osc.setLength(0);
                    }else if(ch==27)state=State.END;
                    else{state=State.OSC;if(osc.length()<64)osc.append(ch);}
                }
            }
        }
        if(tail.length()>0&&CONFIRM.matcher(tail).find()){
            tail.setLength(0);return Signal.ATTENTION;
        }
        return signal;
    }
}
