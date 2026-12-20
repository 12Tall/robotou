package io.github.robotou.ssh;

import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.widget.Button;
import java.util.function.IntConsumer;

/** Keep horizontal drags on the pad even when reordered into the scrolling strip. */
final class DirectionPad implements View.OnTouchListener {
    static final String[] LABELS={"←","↑","↓","→"};
    static final int[] CODES={KeyEvent.KEYCODE_DPAD_LEFT,KeyEvent.KEYCODE_DPAD_UP,
            KeyEvent.KEYCODE_DPAD_DOWN,KeyEvent.KEYCODE_DPAD_RIGHT};
    private final IntConsumer send;
    private final int step;
    private float x,y;
    private boolean active,moved;

    DirectionPad(int step,IntConsumer send){this.step=step;this.send=send;}

    @Override public boolean onTouch(View view,MotionEvent event){
        Button button=(Button)view;
        if(event.getActionMasked()==MotionEvent.ACTION_DOWN && view.getParent()!=null)
            view.getParent().requestDisallowInterceptTouchEvent(true);
        switch(event.getActionMasked()){
            case MotionEvent.ACTION_DOWN -> {
                x=event.getX();y=event.getY();
                active=true;moved=false;
                button.setPressed(true);
            }
            case MotionEvent.ACTION_MOVE,MotionEvent.ACTION_UP -> {
                if(!active)return true;
                float dx=event.getX()-x,dy=event.getY()-y;
                boolean horizontal=Math.abs(dx)>Math.abs(dy);
                float distance=horizontal?dx:dy;
                int count=(int)(Math.abs(distance)/step);
                if(count>0){
                    int i=horizontal?(dx<0?0:3):(dy<0?1:2);
                    moved=true;
                    if(button.getBackground() instanceof DirectionIcon icon)icon.point(i);
                    for(int n=0;n<Math.min(count,12);n++)send.accept(CODES[i]);
                    float rest=distance%step;
                    x=event.getX()-(horizontal?rest:0);
                    y=event.getY()-(horizontal?0:rest);
                }
                if(event.getActionMasked()==MotionEvent.ACTION_UP){
                    reset(button);
                    if(!moved)button.performClick();
                }
            }
            case MotionEvent.ACTION_CANCEL,MotionEvent.ACTION_POINTER_DOWN -> reset(button);
        }
        return true;
    }
    private void reset(Button button){
        active=false;
        button.setPressed(false);
        if(button.getBackground() instanceof DirectionIcon icon)icon.point(-1);
    }
}
