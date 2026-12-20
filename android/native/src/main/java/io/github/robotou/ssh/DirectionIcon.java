package io.github.robotou.ssh;

import android.graphics.*;
import android.graphics.drawable.Drawable;

/** Four rounded chevrons around a thumb rest. Brighten only the active direction. */
final class DirectionIcon extends Drawable {
    private final Paint ink=new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Path chevron=new Path();
    private int active=-1;
    DirectionIcon(){
        ink.setStrokeCap(Paint.Cap.ROUND);
        ink.setStrokeJoin(Paint.Join.ROUND);
        chevron.moveTo(-3.5f,-10);chevron.lineTo(0,-13.5f);chevron.lineTo(3.5f,-10);
    }
    void point(int index){active=index;invalidateSelf();}
    @Override public void draw(Canvas c){
        Rect b=getBounds();
        float scale=Math.min(b.width(),b.height())/48f;
        c.save();c.translate(b.exactCenterX(),b.exactCenterY());c.scale(scale,scale);
        ink.setStyle(Paint.Style.FILL);ink.setColor(0xff263644);
        c.drawRoundRect(-20,-20,20,20,13,13,ink);
        ink.setColor(NativeActivity.GREEN);c.drawCircle(0,0,3.2f,ink);
        ink.setStyle(Paint.Style.STROKE);ink.setStrokeWidth(2.1f);
        for(int i=0;i<4;i++){
            int direction=switch(i){case 0->1;case 1->3;case 2->2;default->0;};
            ink.setColor(active==direction?NativeActivity.GREEN:active<0?NativeActivity.INK:0xff79909f);
            c.drawPath(chevron,ink);c.rotate(90);
        }
        c.restore();
    }
    @Override public void setAlpha(int alpha){ink.setAlpha(alpha);}
    @Override public void setColorFilter(ColorFilter filter){ink.setColorFilter(filter);}
    @Override public int getOpacity(){return PixelFormat.TRANSLUCENT;}
}
