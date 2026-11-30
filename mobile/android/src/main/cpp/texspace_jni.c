#include <jni.h>
#include <stddef.h>
#include <stdint.h>
#include "texspace.h"

static jstring take_rust_string(JNIEnv* env, char* ptr) {
    if (!ptr) {
        return (*env)->NewStringUTF(env, "{}");
    }
    jstring out = (*env)->NewStringUTF(env, ptr);
    texspace_free_string(ptr);
    return out;
}

JNIEXPORT jlong JNICALL
Java_dev_texspace_TexspaceNative_open(JNIEnv* env, jclass cls, jstring dbPath, jstring overlaysJson) {
    (void)cls;
    if (!dbPath) return 0;
    const char* p = (*env)->GetStringUTFChars(env, dbPath, NULL);
    TexspaceHandle* h = NULL;
    if (overlaysJson) {
        const char* ov = (*env)->GetStringUTFChars(env, overlaysJson, NULL);
        h = texspace_open_with_overlays(p, ov);
        (*env)->ReleaseStringUTFChars(env, overlaysJson, ov);
    } else {
        h = texspace_open(p);
    }
    (*env)->ReleaseStringUTFChars(env, dbPath, p);
    return (jlong)(intptr_t)h;
}

JNIEXPORT jlong JNICALL
Java_dev_texspace_TexspaceNative_openPacks(JNIEnv* env, jclass cls, jstring packsJson, jstring overlaysJson) {
    (void)cls;
    if (!packsJson) return 0;
    const char* packs = (*env)->GetStringUTFChars(env, packsJson, NULL);
    const char* ov = overlaysJson ? (*env)->GetStringUTFChars(env, overlaysJson, NULL) : NULL;
    TexspaceHandle* h = texspace_open_packs(packs, ov);
    (*env)->ReleaseStringUTFChars(env, packsJson, packs);
    if (overlaysJson && ov) (*env)->ReleaseStringUTFChars(env, overlaysJson, ov);
    return (jlong)(intptr_t)h;
}

JNIEXPORT void JNICALL
Java_dev_texspace_TexspaceNative_close(JNIEnv* env, jclass cls, jlong handle) {
    (void)env; (void)cls;
    if (handle != 0) {
        texspace_close((TexspaceHandle*)(intptr_t)handle);
    }
}

JNIEXPORT jstring JNICALL
Java_dev_texspace_TexspaceNative_version(JNIEnv* env, jclass cls) {
    (void)cls;
    const char* v = texspace_version();
    return (*env)->NewStringUTF(env, v ? v : "0.2.0");
}

JNIEXPORT jint JNICALL
Java_dev_texspace_TexspaceNative_decompressZstd(
    JNIEnv* env, jclass cls, jstring srcZstPath, jstring dstPath
) {
    (void)cls;
    if (!srcZstPath || !dstPath) return -1;
    const char* src = (*env)->GetStringUTFChars(env, srcZstPath, NULL);
    const char* dst = (*env)->GetStringUTFChars(env, dstPath, NULL);
    int rc = texspace_decompress_zstd(src, dst);
    (*env)->ReleaseStringUTFChars(env, srcZstPath, src);
    (*env)->ReleaseStringUTFChars(env, dstPath, dst);
    return (jint)rc;
}

JNIEXPORT jstring JNICALL
Java_dev_texspace_TexspaceNative_metaJson(JNIEnv* env, jclass cls, jlong handle) {
    (void)cls;
    return take_rust_string(env, texspace_meta_json((const TexspaceHandle*)(intptr_t)handle));
}

JNIEXPORT jstring JNICALL
Java_dev_texspace_TexspaceNative_searchJson(JNIEnv* env, jclass cls, jlong handle, jstring query, jstring optsJson) {
    (void)cls;
    if (!query) return (*env)->NewStringUTF(env, "{}");
    const char* q = (*env)->GetStringUTFChars(env, query, NULL);
    const char* o = optsJson ? (*env)->GetStringUTFChars(env, optsJson, NULL) : NULL;
    char* res = texspace_search_json((const TexspaceHandle*)(intptr_t)handle, q, o);
    (*env)->ReleaseStringUTFChars(env, query, q);
    if (optsJson && o) (*env)->ReleaseStringUTFChars(env, optsJson, o);
    return take_rust_string(env, res);
}

JNIEXPORT jstring JNICALL
Java_dev_texspace_TexspaceNative_autocompleteJson(JNIEnv* env, jclass cls, jlong handle, jstring prefix, jstring optsJson) {
    (void)cls;
    if (!prefix) return (*env)->NewStringUTF(env, "{}");
    const char* p = (*env)->GetStringUTFChars(env, prefix, NULL);
    const char* o = optsJson ? (*env)->GetStringUTFChars(env, optsJson, NULL) : NULL;
    char* res = texspace_autocomplete_json((const TexspaceHandle*)(intptr_t)handle, p, o);
    (*env)->ReleaseStringUTFChars(env, prefix, p);
    if (optsJson && o) (*env)->ReleaseStringUTFChars(env, optsJson, o);
    return take_rust_string(env, res);
}

JNIEXPORT jstring JNICALL
Java_dev_texspace_TexspaceNative_reverseJson(
    JNIEnv* env, jclass cls, jlong handle, jdouble lat, jdouble lon, jdouble radiusM, jint limit
) {
    (void)cls;
    char* res = texspace_reverse_json(
        (const TexspaceHandle*)(intptr_t)handle,
        lat,
        lon,
        radiusM,
        (size_t)(limit > 0 ? limit : 5),
        "compact"
    );
    return take_rust_string(env, res);
}

JNIEXPORT jstring JNICALL
Java_dev_texspace_TexspaceNative_batchJson(
    JNIEnv* env, jclass cls, jlong handle, jstring queriesJson, jint limit, jstring profile
) {
    (void)cls;
    if (!queriesJson) return (*env)->NewStringUTF(env, "[]");
    const char* q = (*env)->GetStringUTFChars(env, queriesJson, NULL);
    const char* prof = profile ? (*env)->GetStringUTFChars(env, profile, NULL) : NULL;
    char* res = texspace_batch_json(
        (const TexspaceHandle*)(intptr_t)handle,
        q,
        (size_t)(limit > 0 ? limit : 1),
        prof
    );
    (*env)->ReleaseStringUTFChars(env, queriesJson, q);
    if (profile && prof) (*env)->ReleaseStringUTFChars(env, profile, prof);
    return take_rust_string(env, res);
}
