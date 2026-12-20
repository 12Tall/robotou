package com.termux.view;

import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Typeface;
import android.text.InputType;
import android.view.*;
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
    }

    public static final class Buffer extends TerminalOutput {
        final Listener listener;
        final TerminalEmulator vt;
        private int top;
        public Buffer(Listener listener) {
            this.listener=listener;
            vt=new TerminalEmulator(this,80,24,8,16,1000,null);
        }
        public void append(byte[] bytes) {
            vt.append(bytes,bytes.length);
            if (top<0) top=Math.max(-vt.getScreen().getActiveTranscriptRows(),top-vt.getScrollCounter());
            vt.clearScrollCounter();
        }
        public int cols(){return vt.mColumns;}
        public int rows(){return vt.mRows;}
        public String text(){return vt.getScreen().getTranscriptText();}
        public void paste(String value){vt.paste(value);}
        @Override public void write(byte[] bytes,int offset,int length) {
            listener.write(Arrays.copyOfRange(bytes,offset,offset+length));
        }
        @Override public void onBell(){}
        @Override public void onColorsChanged(){}
        @Override public void titleChanged(String old,String current){}
        // Do not let escape sequences on a remote host access the system clipboard.
        @Override public void onCopyTextToClipboard(String text){}
        @Override public void onPasteTextFromClipboard(){}
    }

    private final Buffer buffer;
    private final GestureDetector gestures;
    private final ScaleGestureDetector zoom;
    private TerminalRenderer renderer;
    private float font,dy;
    private boolean ctrl,shift;

    public TerminalPane(Context c,Buffer buffer) {
        super(c);
        this.buffer=buffer;
        setFocusableInTouchMode(true);
        setBackgroundColor(0xff000000);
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
            @Override public boolean onDown(MotionEvent e){dy=0;return true;}
            @Override public boolean onSingleTapUp(MotionEvent e){return performClick();}
            @Override public void onLongPress(MotionEvent e){buffer.listener.copy();}
            @Override public boolean onScroll(MotionEvent e,MotionEvent next,float x,float y){
                if(zoom.isInProgress())return false;
                dy+=y;
                int rows=(int)(dy/renderer.mFontLineSpacing);
                dy-=rows*renderer.mFontLineSpacing;
                buffer.top=Math.min(0,Math.max(-buffer.vt.getScreen().getActiveTranscriptRows(),buffer.top+rows));
                postInvalidateOnAnimation();
                return true;
            }
        });
    }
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
    // GestureDetector routes a single tap through performClick, excluding pinch and scroll.
    @android.annotation.SuppressLint("ClickableViewAccessibility")
    @Override public boolean onTouchEvent(MotionEvent e){
        zoom.onTouchEvent(e);gestures.onTouchEvent(e);return true;
    }
    @Override protected void onSizeChanged(int w,int h,int oldW,int oldH){fit();}
    private void fit(){
        if(getWidth()<1 || getHeight()<1)return;
        int cols=Math.min(600,(int)(getWidth()/renderer.mFontWidth));
        int rows=Math.min(300,(getHeight()-renderer.mFontLineSpacingAndAscent)/renderer.mFontLineSpacing);
        if(cols<4 || rows<2)return;
        if(cols!=buffer.cols() || rows!=buffer.rows()){
            buffer.vt.resize(cols,rows,Math.round(renderer.mFontWidth),renderer.mFontLineSpacing);
            buffer.top=0;
            buffer.listener.resize(cols,rows);
        }
        invalidate();
    }
    @Override protected void onDraw(Canvas canvas){
        renderer.render(buffer.vt,canvas,buffer.top,-1,-1,-1,-1);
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
        clearModifiers();
        if(buffer.top!=0){buffer.top=0;invalidate();}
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
    @Override public boolean onCheckIsTextEditor(){return true;}
    @Override public InputConnection onCreateInputConnection(EditorInfo out){
        out.inputType=InputType.TYPE_CLASS_TEXT|InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS|InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD;
        out.imeOptions=EditorInfo.IME_ACTION_NONE|EditorInfo.IME_FLAG_NO_EXTRACT_UI|EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING;
        return new BaseInputConnection(this,true){
            @Override public boolean commitText(CharSequence text,int cursor){
                getEditable().clear();
                type(text.toString().replace('\n','\r'));
                return true;
            }
            @Override public boolean finishComposingText(){
                if(getEditable().length()>0)commitText(getEditable().toString(),1);
                return super.finishComposingText();
            }
            @Override public boolean deleteSurroundingText(int before,int after){
                if(getEditable().length()>0)return super.deleteSurroundingText(before,after);
                for(int n=0;n<Math.min(64,before);n++)type("\177");
                if(after>0)key(KeyEvent.KEYCODE_FORWARD_DEL,0);
                return true;
            }
            @Override public boolean performEditorAction(int action){type("\r");return true;}
        };
    }
}
