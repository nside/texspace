cmake_minimum_required(VERSION 3.22.1)
project(texspace_jni C)

add_library(texspace_ffi SHARED IMPORTED)
set_target_properties(texspace_ffi PROPERTIES
    IMPORTED_LOCATION "${CMAKE_CURRENT_SOURCE_DIR}/../jniLibs/${ANDROID_ABI}/libtexspace_ffi.so"
)

add_library(texspace_jni SHARED texspace_jni.c)
target_include_directories(texspace_jni PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}")
target_link_libraries(texspace_jni texspace_ffi log)
