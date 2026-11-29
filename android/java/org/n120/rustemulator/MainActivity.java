package org.n120.rustemulator;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Looper;
import android.provider.OpenableColumns;
import android.util.Log;
import android.view.Gravity;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.TextView;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.nio.ByteBuffer;

public final class MainActivity extends Activity {
    private static final int KIB = 1024;
    private static final int MIB = 1024 * KIB;
    private static final int SESSION_LIMIT = 64 * MIB + 20;
    private static final int PICK_INTERNAL = 1;
    private static final int PICK_A = 2;
    private static final int PICK_B = 3;
    private static final int PICK_SESSION = 4;
    private static final long FRAME_NS = 16_666_667;
    private static final long STATS_NS = 500_000_000;
    private static final String[] SPEED_LABELS = {"0.5×", "1×", "1.5×", "2×", "Unlimited"};
    private static final double[] SPEEDS = {0.5, 1.0, 1.5, 2.0, 0.0};

    private final Handler ui = new Handler(Looper.getMainLooper());
    private final ByteBuffer pixels = ByteBuffer.allocateDirect(320 * 240 * 2);
    private final Object frameLock = new Object();
    private final Uri[] firmware = new Uri[3];
    private HandlerThread thread;
    private Handler worker;
    private CalculatorView calculator;
    private TextView status;
    private Button run;
    private Button reset;
    private Button speed;
    private File checkpoint;
    private boolean destroyed;
    private boolean uiLoaded;
    private boolean uiRunning;
    private int speedChoice;

    // The emulation worker exclusively owns the native handle and scheduling state.
    private long handle;
    private boolean loaded;
    private boolean foreground;
    private boolean wantsRun = true;
    private long nextFrame;
    private long nextStats;
    private int brightness;
    private boolean framePending;
    private boolean framePosted;

    @Override
    public void onCreate(Bundle state) {
        super.onCreate(state);
        checkpoint = new File(getFilesDir(), "last-session.n120");
        speedChoice = getPreferences(MODE_PRIVATE).getInt("speed", 1);
        if (speedChoice < 0 || speedChoice >= SPEEDS.length) speedChoice = 1;
        if (state != null) {
            String[] selection = state.getStringArray("firmware");
            if (selection != null) {
                for (int i = 0; i < firmware.length; i++) {
                    if (selection[i] != null) firmware[i] = Uri.parse(selection[i]);
                }
            }
        }

        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(0xff151c25);
        root.setPadding(dp(8), dp(4), dp(8), dp(4));

        LinearLayout controls = new LinearLayout(this);
        controls.setGravity(Gravity.CENTER);
        Button files = button("Firmware", this::showFirmware);
        run = button("Run", () -> {
            boolean resume = !uiRunning;
            worker.post(() -> {
                wantsRun = resume;
                applyRunning();
                refresh();
            });
        });
        reset = button("Reset", () -> worker.post(() -> {
            report(Native.reset(handle));
            refresh();
        }));
        speed = button(SPEED_LABELS[speedChoice], this::showSpeed);
        for (Button button : new Button[]{files, run, reset, speed}) {
            controls.addView(button, new LinearLayout.LayoutParams(0, dp(48), 1));
        }
        root.addView(controls);

        status = new TextView(this);
        status.setTextColor(0xffdce6ef);
        status.setGravity(Gravity.CENTER);
        status.setPadding(dp(4), 0, dp(4), dp(2));
        status.setText("Choose local N120 firmware to begin");
        root.addView(status);

        calculator = new CalculatorView(this, (key, down) ->
                worker.post(() -> Native.key(handle, key, down)));
        root.addView(calculator, new LinearLayout.LayoutParams(-1, 0, 1));
        setContentView(root);
        setControls(false, false);

        thread = new HandlerThread("n120-emulation");
        thread.start();
        worker = new Handler(thread.getLooper());
        double initialSpeed = SPEEDS[speedChoice];
        worker.post(() -> {
            handle = Native.create();
            Native.speed(handle, initialSpeed);
            if (checkpoint.isFile()) {
                String error = Native.checkpoint(handle, checkpoint.getAbsolutePath(), true);
                if (error == null) {
                    loaded = true;
                    applyRunning();
                    refresh();
                } else {
                    report("Saved session could not be opened: " + error);
                }
            }
        });
    }

    @Override
    protected void onResume() {
        super.onResume();
        worker.post(() -> {
            foreground = true;
            applyRunning();
            refresh();
        });
    }

    @Override
    protected void onPause() {
        calculator.releaseTouches();
        worker.post(() -> {
            foreground = false;
            worker.removeCallbacks(pump);
            if (loaded) {
                Native.run(handle, false);
                report(Native.checkpoint(handle, checkpoint.getAbsolutePath(), false));
            }
        });
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        destroyed = true;
        worker.post(() -> {
            worker.removeCallbacks(pump);
            Native.destroy(handle);
            thread.quitSafely();
        });
        super.onDestroy();
    }

    @Override
    protected void onSaveInstanceState(Bundle state) {
        String[] selection = new String[firmware.length];
        for (int i = 0; i < firmware.length; i++) {
            if (firmware[i] != null) selection[i] = firmware[i].toString();
        }
        state.putStringArray("firmware", selection);
        super.onSaveInstanceState(state);
    }

    private int dp(int value) {
        return Math.round(value * getResources().getDisplayMetrics().density);
    }

    private Button button(String label, Runnable action) {
        Button button = new Button(this);
        button.setText(label);
        button.setTextSize(12);
        button.setAllCaps(false);
        button.setMinWidth(0);
        button.setMinimumWidth(0);
        button.setPadding(dp(2), 0, dp(2), 0);
        button.setOnClickListener(view -> action.run());
        return button;
    }

    private void setControls(boolean hasFirmware, boolean running) {
        uiLoaded = hasFirmware;
        uiRunning = running;
        run.setEnabled(hasFirmware);
        reset.setEnabled(hasFirmware);
        run.setText(running ? "Pause" : "Run");
        calculator.setKeepScreenOn(running);
    }

    private void showSpeed() {
        new AlertDialog.Builder(this).setTitle("Target speed")
                .setSingleChoiceItems(SPEED_LABELS, speedChoice, (dialog, index) -> {
                    speedChoice = index;
                    speed.setText(SPEED_LABELS[index]);
                    getPreferences(MODE_PRIVATE).edit().putInt("speed", index).apply();
                    worker.post(() -> {
                        Native.speed(handle, SPEEDS[index]);
                        refresh();
                    });
                    dialog.dismiss();
                })
                .setNegativeButton("Cancel", null).show();
    }

    private void showFirmware() {
        String[] choices = {
            "Internal flash  ·  " + fileLabel(firmware[0], "Required"),
            "External slot A  ·  " + fileLabel(firmware[1], "Optional"),
            "External slot B  ·  " + fileLabel(firmware[2], "Optional"),
            "Open .n120 session"
        };
        AlertDialog dialog = new AlertDialog.Builder(this).setTitle("Load N120 firmware")
                .setItems(choices, (unused, index) -> chooseFile(index + 1))
                .setPositiveButton("Load and run", (unused, button) -> boot())
                .setNeutralButton("Clear choices", (unused, button) -> {
                    for (int i = 0; i < firmware.length; i++) firmware[i] = null;
                    showFirmware();
                })
                .setNegativeButton("Cancel", null).show();
        dialog.getButton(AlertDialog.BUTTON_POSITIVE).setEnabled(firmware[0] != null);
    }

    private String fileLabel(Uri uri, String fallback) {
        if (uri == null) return fallback;
        try (Cursor cursor = getContentResolver().query(uri,
                new String[]{OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) return cursor.getString(0);
        } catch (RuntimeException ignored) {
            // The provider may have revoked access since the picker returned.
        }
        return "File selected";
    }

    private void chooseFile(int request) {
        Intent picker = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        picker.addCategory(Intent.CATEGORY_OPENABLE);
        picker.setType("*/*");
        try {
            startActivityForResult(picker, request);
        } catch (android.content.ActivityNotFoundException error) {
            report("No system document picker is available");
        }
    }

    @Override
    protected void onActivityResult(int request, int result, Intent intent) {
        super.onActivityResult(request, result, intent);
        if (request < PICK_INTERNAL || request > PICK_SESSION) return;
        Uri uri = result == RESULT_OK && intent != null ? intent.getData() : null;
        if (request == PICK_SESSION && uri != null) {
            load(() -> Native.restore(handle, read(uri, SESSION_LIMIT)));
        } else {
            if (uri != null) firmware[request - 1] = uri;
            showFirmware();
        }
    }

    private void boot() {
        Uri[] selected = firmware.clone();
        load(() -> Native.boot(handle, read(selected[0], 512 * KIB),
                read(selected[1], (selected[2] == null ? 8 : 4) * MIB),
                read(selected[2], 4 * MIB)));
    }

    private interface Import {
        String run() throws IOException;
    }

    private void load(Import input) {
        status.setText("Opening local file…");
        worker.post(() -> {
            try {
                String error = input.run();
                if (error == null) {
                    loaded = true;
                    wantsRun = true;
                } else {
                    report(error);
                }
            } catch (IOException | SecurityException error) {
                report("Could not open file: " + error.getMessage());
            }
            applyRunning();
            refresh();
        });
    }

    private byte[] read(Uri uri, int limit) throws IOException {
        if (uri == null) return null;
        try (InputStream stream = getContentResolver().openInputStream(uri)) {
            if (stream == null) throw new IOException("file is unavailable");
            ByteArrayOutputStream data = new ByteArrayOutputStream();
            byte[] chunk = new byte[32 * KIB];
            int count;
            while ((count = stream.read(chunk)) != -1) {
                if (count > limit - data.size()) throw new IOException("image exceeds the size limit");
                data.write(chunk, 0, count);
            }
            return data.toByteArray();
        }
    }

    private void applyRunning() {
        if (!loaded) return;
        report(Native.run(handle, foreground && wantsRun));
    }

    private void refresh() {
        worker.removeCallbacks(pump);
        if (!foreground) return;
        nextFrame = 0;
        nextStats = 0;
        pump.run();
    }

    private final Runnable pump = this::pumpOnce;

    private void pumpOnce() {
        if (!foreground || !loaded) {
            ui.post(() -> {
                if (destroyed) return;
                setControls(false, false);
                status.setText("Choose local N120 firmware to begin");
            });
            return;
        }
        long delay = Native.tick(handle);
        long now = System.nanoTime();
        if (now >= nextFrame || delay < 0) {
            publishFrame();
            nextFrame = now + FRAME_NS;
        }
        if (now >= nextStats || delay < 0) {
            publishStatus();
            nextStats = now + STATS_NS;
        }
        if (delay == 0) worker.post(pump);
        else if (delay > 0) worker.postDelayed(pump, Math.min(2, (delay + 999) / 1000));
    }

    private void publishFrame() {
        synchronized (frameLock) {
            int update = Native.frame(handle, pixels);
            int level = update & 0xff;
            if (level == brightness && (update & 0x100) == 0) return;
            brightness = level;
            framePending |= (update & 0x100) != 0;
            if (framePosted) return;
            framePosted = true;
        }
        ui.post(() -> {
            synchronized (frameLock) {
                framePosted = false;
                if (destroyed) return;
                calculator.updateLcd(framePending ? pixels : null, brightness);
                framePending = false;
            }
        });
    }

    private void publishStatus() {
        String summary = Native.status(handle);
        boolean running = Native.running(handle);
        if (Log.isLoggable("N120Perf", Log.DEBUG)) Log.d("N120Perf", summary);
        ui.post(() -> {
            if (destroyed) return;
            if (!uiLoaded || running != uiRunning) setControls(true, running);
            status.setText(summary);
        });
    }

    private void report(String error) {
        if (error == null) return;
        Log.e("N120", error);
        ui.post(() -> {
            if (!destroyed && !isFinishing()) new AlertDialog.Builder(this)
                    .setMessage(error).setPositiveButton("OK", null).show();
        });
    }
}
