#include <jni.h>
#include <stdbool.h>
#include <stdint.h>

typedef struct Mobile Mobile;

extern Mobile *n120_create(void);
extern void n120_destroy(Mobile *);
extern void n120_boot(Mobile *, const uint8_t *, size_t, const uint8_t *, size_t,
                      const uint8_t *, size_t, char *);
extern void n120_restore(Mobile *, const uint8_t *, size_t, char *);
extern void n120_checkpoint(Mobile *, const char *, bool, char *);
extern void n120_run(Mobile *, bool, char *);
extern void n120_reset(Mobile *, char *);
extern void n120_speed(Mobile *, double);
extern int64_t n120_tick(Mobile *);
extern int32_t n120_frame(Mobile *, uint16_t *, size_t);
extern int32_t n120_hit_key(float, float);
extern void n120_key(Mobile *, int32_t, bool);
extern void n120_status(Mobile *, char *);
extern bool n120_running(const Mobile *);

#define JNI_METHOD(name) Java_org_n120_rustemulator_Native_##name
#define MOBILE ((Mobile *)(uintptr_t)handle)
#define MESSAGE_SIZE 512

static jstring error_result(JNIEnv *env, const char *message) {
    return *message ? (*env)->NewStringUTF(env, message) : NULL;
}

JNIEXPORT jlong JNICALL JNI_METHOD(create)(JNIEnv *env, jclass cls) {
    return (jlong)(uintptr_t)n120_create();
}

JNIEXPORT void JNICALL JNI_METHOD(destroy)(JNIEnv *env, jclass cls, jlong handle) {
    n120_destroy(MOBILE);
}

JNIEXPORT jstring JNICALL JNI_METHOD(boot)(JNIEnv *env, jclass cls, jlong handle,
                                            jbyteArray internal, jbyteArray slot_a, jbyteArray slot_b) {
    jbyteArray inputs[] = {internal, slot_a, slot_b};
    jbyte *data[3] = {NULL};
    jsize lengths[3] = {0};
    char error[MESSAGE_SIZE] = {0};

    for (int i = 0; i < 3; ++i) {
        if (inputs[i] == NULL) continue;
        lengths[i] = (*env)->GetArrayLength(env, inputs[i]);
        if (lengths[i] == 0) continue;
        data[i] = (*env)->GetByteArrayElements(env, inputs[i], NULL);
        if (data[i] == NULL) goto release;
    }

    n120_boot(MOBILE, (const uint8_t *)data[0], lengths[0], (const uint8_t *)data[1],
              lengths[1], (const uint8_t *)data[2], lengths[2], error);
release:
    for (int i = 0; i < 3; ++i) {
        if (data[i] != NULL) (*env)->ReleaseByteArrayElements(env, inputs[i], data[i], JNI_ABORT);
    }
    return error_result(env, error);
}

JNIEXPORT jstring JNICALL JNI_METHOD(restore)(JNIEnv *env, jclass cls, jlong handle,
                                               jbyteArray input) {
    jsize size = (*env)->GetArrayLength(env, input);
    jbyte *data = size ? (*env)->GetByteArrayElements(env, input, NULL) : NULL;
    if (size && !data) return NULL;
    char error[MESSAGE_SIZE];
    n120_restore(MOBILE, (const uint8_t *)data, size, error);
    if (data) (*env)->ReleaseByteArrayElements(env, input, data, JNI_ABORT);
    return error_result(env, error);
}

JNIEXPORT jstring JNICALL JNI_METHOD(checkpoint)(JNIEnv *env, jclass cls, jlong handle,
                                                  jstring path, jboolean read) {
    const char *name = (*env)->GetStringUTFChars(env, path, NULL);
    if (!name) return NULL;
    char error[MESSAGE_SIZE];
    n120_checkpoint(MOBILE, name, read != JNI_FALSE, error);
    (*env)->ReleaseStringUTFChars(env, path, name);
    return error_result(env, error);
}

JNIEXPORT jstring JNICALL JNI_METHOD(run)(JNIEnv *env, jclass cls, jlong handle, jboolean run) {
    char error[MESSAGE_SIZE];
    n120_run(MOBILE, run != JNI_FALSE, error);
    return error_result(env, error);
}

JNIEXPORT jstring JNICALL JNI_METHOD(reset)(JNIEnv *env, jclass cls, jlong handle) {
    char error[MESSAGE_SIZE];
    n120_reset(MOBILE, error);
    return error_result(env, error);
}

JNIEXPORT void JNICALL JNI_METHOD(speed)(JNIEnv *env, jclass cls, jlong handle, jdouble speed) {
    n120_speed(MOBILE, speed);
}

JNIEXPORT jlong JNICALL JNI_METHOD(tick)(JNIEnv *env, jclass cls, jlong handle) {
    return n120_tick(MOBILE);
}

JNIEXPORT jint JNICALL JNI_METHOD(frame)(JNIEnv *env, jclass cls, jlong handle, jobject buffer) {
    jlong size = (*env)->GetDirectBufferCapacity(env, buffer);
    if (size < 0 || size % 2 != 0) return 0;
    return n120_frame(MOBILE, (*env)->GetDirectBufferAddress(env, buffer), (size_t)size / 2);
}

JNIEXPORT jint JNICALL JNI_METHOD(hitKey)(JNIEnv *env, jclass cls, jfloat x, jfloat y) {
    return n120_hit_key(x, y);
}

JNIEXPORT void JNICALL JNI_METHOD(key)(JNIEnv *env, jclass cls, jlong handle, jint index, jboolean down) {
    n120_key(MOBILE, index, down != JNI_FALSE);
}

JNIEXPORT jstring JNICALL JNI_METHOD(status)(JNIEnv *env, jclass cls, jlong handle) {
    char status[MESSAGE_SIZE];
    n120_status(MOBILE, status);
    return (*env)->NewStringUTF(env, status);
}

JNIEXPORT jboolean JNICALL JNI_METHOD(running)(JNIEnv *env, jclass cls, jlong handle) {
    return n120_running(MOBILE);
}
