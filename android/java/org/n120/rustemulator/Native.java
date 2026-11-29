package org.n120.rustemulator;

import java.nio.ByteBuffer;

final class Native {
    static { System.loadLibrary("n120"); }

    static native long create();
    static native void destroy(long handle);
    static native String boot(long handle, byte[] internal, byte[] a, byte[] b);
    static native String restore(long handle, byte[] data);
    static native String checkpoint(long handle, String path, boolean read);
    static native String run(long handle, boolean run);
    static native String reset(long handle);
    static native void speed(long handle, double multiplier);
    static native long tick(long handle);
    static native int frame(long handle, ByteBuffer pixels);
    static native int hitKey(float x, float y);
    static native void key(long handle, int key, boolean down);
    static native String status(long handle);
    static native boolean running(long handle);

    private Native() {}
}
