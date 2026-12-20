package com.termux.view;

import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Typeface;
import android.text.Editable;
import android.text.InputType;
import android.text.Selection;
import android.view.*;
import android.widget.OverScroller;
import android.view.inputmethod.*;
import com.termux.terminal.KeyHandler;
import com.termux.terminal.TerminalEmulator;
import com.termux.terminal.TerminalOutput;
import java.util.Arrays;

/** One visible canvas. Background sessions keep only their bounded VT buffers. */
// Instantiated with a live buffer only. Never inflated from a layout.
@android.annotation.SuppressLint("ViewConstructor")
public final class TerminalPane extends View {
    public interface Listener {
        void write(byte[] bytes);
        void resize(int cols, int rows);
        void copy();
        void paste();
        void modifiersConsumed();
        default void bell(){}
        default void interaction(){}
        default void submit(String line){}
        default void choice(String line,String key){}
    }

    public enum ScrollMode { AUTO, LOCAL, PAGES }
    private enum Route { HISTORY, MOUSE, PAGE }
    public static final class Buffer extends TerminalOutput {
        final Listener listener;
        final TerminalEmulator vt;
        private int top;
        private ScrollMode mode=ScrollMode.AUTO;
        // Share the heap with up to eight terminals. A wide row also holds per-cell styles.
        static final int HISTORY=(int)Math.max(2000,Math.min(10000,Runtime.getRuntime().maxMemory()/8/4/1600));
        public Buffer(Listener listener) {
            this.listener=listener;
            vt=new TerminalEmulator(this,80,24,8,16,HISTORY,null);
        }
        public void append(byte[] bytes) {
            boolean alt=vt.isAlternateBufferActive();
            vt.append(bytes,bytes.length);
            if(alt!=vt.isAlternateBufferActive())top=0;
            if (top<0) top=Math.max(-vt.getScreen().getActiveTranscriptRows(),top-vt.getScrollCounter());
            vt.clearScrollCounter();
        }
        public int cols(){return vt.mColumns;}
        public int rows(){return vt.mRows;}
        public String cursorLine(){
            if(vt.isAlternateBufferActive())return "";
            return vt.getSelectedText(0,vt.getCursorRow(),vt.mColumns-1,vt.getCursorRow());
        }
        public String text(){return vt.getScreen().getTranscriptText();}
        public void paste(String value){listener.interaction();vt.paste(value);}
        @Override public void write(byte[] bytes,int offset,int length) {
            listener.write(Arrays.copyOfRange(bytes,offset,offset+length));
        }
        @Override public void onBell(){listener.bell();}
        @Override public void onColorsChanged(){}
        @Override public void titleChanged(String old,String current){}
        // Do not let escape sequences on a remote host access the system clipboard.
        @Override public void onCopyTextToClipboard(String text){}
        @Override public void onPasteTextFromClipboard(){}
    }

    private final Buffer buffer;
    private final android.graphics.Paint thumb=new android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG);
    private final GestureDetector gestures;
    private final OverScroller fling;
    private Route drag;
    private int lastFling;
    private boolean multi,trackedTap;
    private int tapRow,tapCol;
    private String tapLine;
    private final ScaleGestureDetector zoom;
    private TerminalRenderer renderer;
    private float font,dy;
    private boolean ctrl,shift;

    public TerminalPane(Context c,Buffer buffer) {
        super(c);
        this.buffer=buffer;
        fling=new OverScroller(c);
        setFocusableInTouchMode(true);
        setBackgroundColor(0xff000000);
        thumb.setColor(0xcc7de1bf);
        setImportantForAutofill(IMPORTANT_FOR_AUTOFILL_NO);
        font=c.getSharedPreferences("display",0).getFloat("font",14);
        renderer=makeRenderer();
        zoom=new ScaleGestureDetector(c,new ScaleGestureDetector.SimpleOnScaleGestureListener(){
            @Override public boolean onScale(ScaleGestureDetector detector) {
                font=Math.max(9f,Math.min(26f,font*detector.getScaleFactor()));
                if (px()!=renderer.mTextSize) {renderer=makeRenderer();fit();}
                return true;
            }
            @Override public void onScaleEnd(ScaleGestureDetector detector) {
                c.getSharedPreferences("display",0).edit().putFloat("font",font).apply();
            }
        });
        gestures=new GestureDetector(c,new GestureDetector.SimpleOnGestureListener(){
            @Override public boolean onDown(MotionEvent e){
                boolean moving=!fling.isFinished();
                fling.forceFinished(true);dy=0;multi=false;drag=route();
                tapCol=column(e);tapRow=row(e);
                trackedTap=buffer.vt.isMouseTrackingActive();
                tapLine=moving?null:liveLine(tapRow,tapCol);
                return true;
            }
            @Override public boolean onSingleTapUp(MotionEvent e){
                if(multi||retired||zoom.isInProgress())return true;
                String line=tapLine;tapLine=null;
                if(line==null)return performClick();
                if(!line.equals(liveLine(tapRow,tapCol))||trackedTap!=buffer.vt.isMouseTrackingActive())return true;
                if(trackedTap){
                    requestFocus();
                    buffer.listener.interaction();
                    buffer.vt.sendMouseEvent(TerminalEmulator.MOUSE_LEFT_BUTTON,tapCol,tapRow,true);
                    buffer.vt.sendMouseEvent(TerminalEmulator.MOUSE_LEFT_BUTTON,tapCol,tapRow,false);
                    return true;
                }
                String key=PromptChoice.key(line,tapCol-1);
                if(key==null)return performClick();
                buffer.listener.choice(line,key);
                return true;
            }
            @Override public void onLongPress(MotionEvent e){buffer.listener.copy();}
            @Override public boolean onScroll(MotionEvent e,MotionEvent next,float x,float y){
                if(multi||zoom.isInProgress()||retired||drag!=route())return true;
                // Finger down reveals older messages, as on a local scroll view.
                float line=renderer.mFontLineSpacing;
                float step=switch(drag){
                    case PAGE -> Math.max(line,Math.min(line*6,getHeight()/3f));
                    case MOUSE -> line*2;
                    case HISTORY -> line;
                };
                dy+=y;
                int steps=(int)(dy/step);
                dy-=steps*step;
                if(steps!=0){
                    scroll(drag,steps,e==null?next:e);
                    if(drag==Route.PAGE)drag=null; // One page per swipe, even on tall screens.
                }
                return true;
            }
            @Override public boolean onFling(MotionEvent start,MotionEvent end,float vx,float vy){
                if(multi||retired||drag!=Route.HISTORY||route()!=drag||Math.abs(vy)<Math.abs(vx))return false;
                int height=renderer.mFontLineSpacing;
                lastFling=0;
                fling.fling(0,0,0,(int)-vy,0,0,(-historyRows()-buffer.top)*height,-buffer.top*height);
                postInvalidateOnAnimation();return true;
            }
        });
        // A quick second tap (e.g. after Cancel) is a new click, not a zoom gesture.
        gestures.setOnDoubleTapListener(null);
    }
    public ScrollMode scrollMode(){return buffer.mode;}
    public int historyRows(){return buffer.vt.getScreen().getActiveTranscriptRows();}
    public int rowsBack(){return -buffer.top;}
    public void scrollMode(ScrollMode mode){
        fling.forceFinished(true);drag=null;buffer.mode=mode;
        if(mode!=ScrollMode.LOCAL)buffer.top=0;
        invalidate();
    }
    public void jump(boolean oldest){
        fling.forceFinished(true);
        buffer.top=oldest?-historyRows():0;
        invalidate();
    }
    private Route route(){
        if(buffer.mode==ScrollMode.LOCAL||buffer.top<0)return Route.HISTORY;
        if(buffer.mode==ScrollMode.PAGES)return Route.PAGE;
        if(buffer.vt.isMouseTrackingActive())return Route.MOUSE;
        return buffer.vt.isAlternateBufferActive()?Route.PAGE:Route.HISTORY;
    }
    private void local(int rows){
        buffer.top=Math.min(0,Math.max(-historyRows(),buffer.top+rows));
        postInvalidateOnAnimation();
    }
    @Override public void computeScroll(){
        if(!retired&&route()==Route.HISTORY&&fling.computeScrollOffset()){
            int pos=fling.getCurrY()/renderer.mFontLineSpacing;
            local(pos-lastFling);lastFling=pos;
        }
    }
    private int column(MotionEvent e){return 1+(int)Math.floor(e.getX()/renderer.mFontWidth);}
    private int row(MotionEvent e){
        return 1+(int)Math.floor((e.getY()-renderer.mFontLineSpacingAndAscent)/renderer.mFontLineSpacing);
    }
    private String liveLine(int row,int col){
        if(buffer.top!=0||buffer.mode==ScrollMode.LOCAL||row<1||row>buffer.rows()||col<1||col>buffer.cols())
            return null;
        return buffer.vt.getSelectedText(0,row-1,buffer.cols()-1,row-1);
    }
    private void scroll(Route target,int steps,MotionEvent event){
        if(target==Route.HISTORY){local(steps);return;}
        // No momentum or repeated key injection after lifting a finger in a remote TUI.
        if(target==Route.PAGE){
            buffer.write(steps<0?"\033[5~":"\033[6~");
            return;
        }
        int count=Math.min(Math.abs(steps),4);
        int col=column(event),row=row(event);
        int button=steps<0?TerminalEmulator.MOUSE_WHEELUP_BUTTON:TerminalEmulator.MOUSE_WHEELDOWN_BUTTON;
        for(int i=0;i<count;i++)buffer.vt.sendMouseEvent(button,col,row,true);
    }
    @Override public boolean onGenericMotionEvent(MotionEvent event){
        if(!retired&&event.getActionMasked()==MotionEvent.ACTION_SCROLL){
            float amount=event.getAxisValue(MotionEvent.AXIS_VSCROLL);
            if(amount!=0){
                fling.forceFinished(true);
                Route target=route();
                int steps=Math.max(1,Math.round(Math.abs(amount)))*(target==Route.HISTORY?3:1);
                scroll(target,amount>0?-steps:steps,event);
                return true;
            }
        }
        return super.onGenericMotionEvent(event);
    }
    @Override protected int computeVerticalScrollRange(){return historyRows()+buffer.rows();}
    @Override protected int computeVerticalScrollOffset(){return historyRows()+buffer.top;}
    @Override protected int computeVerticalScrollExtent(){return buffer.rows();}
    private int px(){return Math.round(font*getResources().getDisplayMetrics().density);}
    private TerminalRenderer makeRenderer(){return new TerminalRenderer(px(),Typeface.MONOSPACE);}
    public boolean ctrl(){return ctrl;}
    public boolean shift(){return shift;}
    public void toggleCtrl(){ctrl=!ctrl;}
    public void toggleShift(){shift=!shift;}
    public void clearModifiers(){
        if(!ctrl&&!shift)return;
        ctrl=shift=false;
        buffer.listener.modifiersConsumed();
    }
    @Override public boolean performClick(){
        super.performClick();
        requestFocus();
        getContext().getSystemService(InputMethodManager.class).showSoftInput(this,0);
        return true;
    }
    // Accessibility clicks open the keyboard. Only physical taps supply a remote cell.
    @android.annotation.SuppressLint("ClickableViewAccessibility")
    @Override public boolean onTouchEvent(MotionEvent e){
        if(retired)return false;
        if(e.getPointerCount()>1)multi=true;
        zoom.onTouchEvent(e);gestures.onTouchEvent(e);
        if(e.getActionMasked()==MotionEvent.ACTION_CANCEL||e.getActionMasked()==MotionEvent.ACTION_UP)tapLine=null;
        return true;
    }
    @Override protected void onSizeChanged(int w,int h,int oldW,int oldH){fit();}
    private void fit(){
        if(getWidth()<1 || getHeight()<1)return;
        int cols=Math.min(600,(int)(getWidth()/renderer.mFontWidth));
        int rows=Math.min(300,(getHeight()-renderer.mFontLineSpacingAndAscent)/renderer.mFontLineSpacing);
        if(cols<4 || rows<2)return;
        if(cols!=buffer.cols() || rows!=buffer.rows()){
            fling.forceFinished(true);
            int anchor=historyRows()+buffer.top;
            boolean keep=buffer.top<0&&cols==buffer.cols();
            buffer.vt.resize(cols,rows,Math.round(renderer.mFontWidth),renderer.mFontLineSpacing);
            buffer.top=keep?Math.min(0,anchor-historyRows()):0;
            buffer.listener.resize(cols,rows);
        }
        invalidate();
    }
    @Override protected void onDraw(Canvas canvas){
        renderer.render(buffer.vt,canvas,buffer.top,-1,-1,-1,-1);
        if(buffer.top<0){
            float width=3*getResources().getDisplayMetrics().density;
            float height=Math.max(6*width,(float)getHeight()*buffer.rows()/computeVerticalScrollRange());
            float y=(getHeight()-height)*computeVerticalScrollOffset()/historyRows();
            canvas.drawRoundRect(getWidth()-width,y,getWidth(),y+height,width/2,width/2,thumb);
        }
    }
    public static String shifted(String value){
        if(value.length()!=1)return value;
        char c=value.charAt(0);
        int i="1234567890-=[]\\;',./`".indexOf(c);
        return String.valueOf(i<0?Character.toUpperCase(c):"!@#$%^&*()_+{}|:\"<>?~".charAt(i));
    }
    public void type(String value){
        if(value.isEmpty())return;
        if(shift)value=shifted(value);
        if(ctrl && value.length()==1){
            char key=Character.toUpperCase(value.charAt(0));
            if(shift && (key=='C'||key=='V')){
                clearModifiers();
                if(key=='C')buffer.listener.copy();else buffer.listener.paste();
                return;
            }
            if(key>='@' && key<='_')value=String.valueOf((char)(key-64));
            else if(key==' ')value="\0";
        }
        writeInput(value);
    }
    private void writeInput(String value){
        fling.forceFinished(true);
        clearModifiers();
        if(buffer.top!=0){buffer.top=0;invalidate();}
        buffer.listener.interaction();
        if(value.equals("\r"))buffer.listener.submit(buffer.cursorLine());
        buffer.write(value);
    }
    public boolean key(int code,int mods){
        if(ctrl)mods|=KeyHandler.KEYMOD_CTRL;
        if(shift)mods|=KeyHandler.KEYMOD_SHIFT;
        String value=KeyHandler.getCode(code,mods,buffer.vt.isCursorKeysApplicationMode(),buffer.vt.isKeypadApplicationMode());
        if(value==null)return false;
        writeInput(value);
        return true;
    }
    @Override public boolean onKeyDown(int code,KeyEvent event){
        if(code==KeyEvent.KEYCODE_BACK || KeyEvent.isModifierKey(code))return super.onKeyDown(code,event);
        if((ctrl||event.isCtrlPressed()) && (shift||event.isShiftPressed())){
            if(code==KeyEvent.KEYCODE_C||code==KeyEvent.KEYCODE_V)clearModifiers();
            if(code==KeyEvent.KEYCODE_C){buffer.listener.copy();return true;}
            if(code==KeyEvent.KEYCODE_V){buffer.listener.paste();return true;}
        }
        int mods=(event.isCtrlPressed()?KeyHandler.KEYMOD_CTRL:0) |
                (event.isAltPressed()?KeyHandler.KEYMOD_ALT:0) | (event.isShiftPressed()?KeyHandler.KEYMOD_SHIFT:0);
        if(key(code,mods))return true;
        int cp=event.getUnicodeChar(event.getMetaState() & ~(KeyEvent.META_CTRL_MASK|KeyEvent.META_ALT_MASK));
        if(cp<=0 || !Character.isValidCodePoint(cp))return super.onKeyDown(code,event);
        if(event.isCtrlPressed())ctrl=true;
        if(event.isAltPressed())buffer.write("\033");
        type(new String(Character.toChars(cp)));
        return true;
    }
    private boolean retired;
    private int imeGeneration;
    public void retire(){retired=true;fling.forceFinished(true);clearModifiers();}
    @Override public boolean onCheckIsTextEditor(){return true;}
    @Override public InputConnection onCreateInputConnection(EditorInfo out){
        // Visible-password and no-suggestions modes disable CJK candidate input on some IMEs.
        out.inputType=InputType.TYPE_CLASS_TEXT|InputType.TYPE_TEXT_VARIATION_NORMAL;
        out.initialSelStart=out.initialSelEnd=0;
        out.imeOptions=EditorInfo.IME_ACTION_NONE|EditorInfo.IME_FLAG_NO_EXTRACT_UI
                |EditorInfo.IME_FLAG_NO_FULLSCREEN|EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING;
        return new TerminalInput(++imeGeneration);
    }

    /** Only the IME's pending composition is editable. The remote shell owns committed text. */
    private final class TerminalInput extends BaseInputConnection {
        private final int generation;
        private boolean closed;
        TerminalInput(int generation){super(TerminalPane.this,true);this.generation=generation;}
        private boolean active(){return !retired&&!closed&&generation==imeGeneration;}
        private void syncSelection(){
            Editable text=getEditable();
            if(!isAttachedToWindow())return;
            getContext().getSystemService(InputMethodManager.class).updateSelection(TerminalPane.this,
                    Selection.getSelectionStart(text),Selection.getSelectionEnd(text),
                    getComposingSpanStart(text),getComposingSpanEnd(text));
        }
        @Override public boolean setComposingText(CharSequence text,int cursor){
            if(!active())return false;
            boolean accepted=super.setComposingText(text,cursor);
            syncSelection();
            return accepted;
        }
        @Override public boolean commitText(CharSequence text,int cursor){
            if(!active())return false;
            String value=text.toString();
            Editable pending=getEditable();
            removeComposingSpans(pending);
            pending.clear();
            Selection.setSelection(pending,0);
            syncSelection();
            type(value.replace("\r\n","\n").replace('\n','\r'));
            return true;
        }
        @Override public boolean finishComposingText(){
            if(!active())return false;
            if(getEditable().length()!=0)return commitText(getEditable(),1);
            return super.finishComposingText();
        }
        @Override public boolean deleteSurroundingText(int before,int after){
            return delete(before,after,false);
        }
        @Override public boolean deleteSurroundingTextInCodePoints(int before,int after){
            return delete(before,after,true);
        }
        private boolean delete(int before,int after,boolean codePoints){
            if(!active()||before<0||after<0)return false;
            Editable pending=getEditable();
            if(pending.length()>0){
                // BaseInputConnection protects the composing span from surrounding
                // deletes. A terminal must never forward these to the shell.
                int pos=Math.max(0,Selection.getSelectionEnd(pending));
                int start=pos-Math.min(before,pos);
                int end=pos+Math.min(after,pending.length()-pos);
                if(codePoints){
                    start=Character.offsetByCodePoints(pending,pos,-Math.min(before,Character.codePointCount(pending,0,pos)));
                    end=Character.offsetByCodePoints(pending,pos,Math.min(after,Character.codePointCount(pending,pos,pending.length())));
                }
                pending.delete(start,end);
                Selection.setSelection(pending,start);
                syncSelection();
                return true;
            }
            for(int n=0;n<Math.min(64,before);n++)type("\177");
            for(int n=0;n<Math.min(64,after);n++)key(KeyEvent.KEYCODE_FORWARD_DEL,0);
            return true;
        }
        @Override public boolean sendKeyEvent(KeyEvent e){
            if(!active())return false;
            if(e.getAction()==KeyEvent.ACTION_MULTIPLE&&e.getKeyCode()==KeyEvent.KEYCODE_UNKNOWN
                    &&e.getCharacters()!=null)return commitText(e.getCharacters(),1);
            if(e.getKeyCode()==KeyEvent.KEYCODE_DEL&&getEditable().length()>0){
                if(e.getAction()==KeyEvent.ACTION_DOWN)delete(1,0,true);
                return true;
            }
            return super.sendKeyEvent(e);
        }
        @Override public boolean performEditorAction(int action){
            if(!active())return false;
            finishComposingText();type("\r");return true;
        }
        @Override public void closeConnection(){
            closed=true;
            getEditable().clear();
            super.closeConnection();
        }
    }
}
