package org.n120.rustemulator;

import android.app.Activity;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.RectF;
import android.util.SparseIntArray;
import android.view.MotionEvent;
import android.view.View;

import java.io.IOException;
import java.io.InputStream;
import java.nio.ByteBuffer;

final class CalculatorView extends View {
    private static final float ART_WIDTH = 1160;
    private static final float ART_HEIGHT = 2221;
    private final Bitmap artwork;
    private final Bitmap screen = Bitmap.createBitmap(320, 240, Bitmap.Config.RGB_565);
    private final RectF lcd = new RectF(185, 184, 977, 778);
    private final RectF body = new RectF(0, 0, ART_WIDTH, ART_HEIGHT);
    private final Paint skinPaint = new Paint(Paint.FILTER_BITMAP_FLAG);
    private final Paint pixelPaint = new Paint();
    private final Paint shade = new Paint();
    private final SparseIntArray touches = new SparseIntArray();
    private final KeySink keys;
    private int brightness;
    private float scale;
    private float left;
    private float top;

    interface KeySink {
        void send(int index, boolean down);
    }

    CalculatorView(Activity activity, KeySink keys) {
        super(activity);
        this.keys = keys;
        try (InputStream stream = activity.getAssets().open("calculator.png")) {
            BitmapFactory.Options options = new BitmapFactory.Options();
            options.inSampleSize = 2;
            artwork = BitmapFactory.decodeStream(stream, null, options);
        } catch (IOException error) {
            throw new IllegalStateException("Calculator artwork is missing", error);
        }
        setContentDescription("N120 calculator LCD and keypad");
    }

    @Override
    protected void onSizeChanged(int width, int height, int beforeWidth, int beforeHeight) {
        scale = Math.min(width / ART_WIDTH, height / ART_HEIGHT);
        left = (width - ART_WIDTH * scale) / 2;
        top = (height - ART_HEIGHT * scale) / 2;
    }

    void updateLcd(ByteBuffer buffer, int level) {
        if (buffer != null) {
            buffer.rewind();
            screen.copyPixelsFromBuffer(buffer);
        }
        brightness = level;
        invalidate();
    }

    @Override
    protected void onDraw(Canvas canvas) {
        super.onDraw(canvas);
        canvas.save();
        canvas.translate(left, top);
        canvas.scale(scale, scale);
        canvas.drawBitmap(artwork, null, body, skinPaint);
        if (brightness == 0) {
            shade.setColor(0xff1c2326);
            canvas.drawRect(lcd, shade);
        } else {
            canvas.drawBitmap(screen, null, lcd, pixelPaint);
            if (brightness < 100) {
                shade.setColor(Math.round((100 - brightness) * 1.9f) << 24);
                canvas.drawRect(lcd, shade);
            }
        }
        canvas.restore();
    }

    private void changeKey(int pointer, int key) {
        int previous = touches.get(pointer, -1);
        if (previous == key) return;
        touches.delete(pointer);
        if (previous >= 0 && touches.indexOfValue(previous) < 0) keys.send(previous, false);
        if (key >= 0) {
            if (touches.indexOfValue(key) < 0) keys.send(key, true);
            touches.put(pointer, key);
        }
    }

    void releaseTouches() {
        while (touches.size() > 0) changeKey(touches.keyAt(0), -1);
    }

    @Override
    public boolean onTouchEvent(MotionEvent event) {
        switch (event.getActionMasked()) {
            case MotionEvent.ACTION_DOWN:
            case MotionEvent.ACTION_POINTER_DOWN:
                updatePointer(event, event.getActionIndex());
                break;
            case MotionEvent.ACTION_MOVE:
                for (int i = 0; i < event.getPointerCount(); i++) updatePointer(event, i);
                break;
            case MotionEvent.ACTION_UP:
                performClick();
                // Fall through and release the final pointer.
            case MotionEvent.ACTION_POINTER_UP:
                changeKey(event.getPointerId(event.getActionIndex()), -1);
                break;
            case MotionEvent.ACTION_CANCEL:
                releaseTouches();
                break;
            default:
                return super.onTouchEvent(event);
        }
        return true;
    }

    @Override
    public boolean performClick() {
        super.performClick();
        return true;
    }

    private void updatePointer(MotionEvent event, int index) {
        if (scale > 0) changeKey(event.getPointerId(index), Native.hitKey(
                (event.getX(index) - left) / scale, (event.getY(index) - top) / scale));
    }
}
