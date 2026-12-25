#pragma once
// The host lends a GL context. Only compile a shader for the matching API.
#if defined(__ANDROID__) || defined(M7_GLES)
#include <GLES3/gl3.h>
#define QUAD_BACKEND M7_DRAW_GLES
#define QUAD_GLSL "#version 300 es\nprecision highp float;\n"
#else
#ifdef __APPLE__
#ifndef GL_SILENCE_DEPRECATION
#define GL_SILENCE_DEPRECATION
#endif
#ifdef M7_GL_CORE
#include <OpenGL/gl3.h>
#else
#ifndef M7_GL21
#define M7_GL21
#endif
#include <OpenGL/gl.h>
#include <OpenGL/glext.h>
#endif
#else
#define GL_GLEXT_PROTOTYPES
#include <GL/gl.h>
#endif
#ifdef M7_GL21
#define QUAD_BACKEND M7_DRAW_GL21
#else
#define QUAD_BACKEND M7_DRAW_OPENGL
#define QUAD_GLSL "#version 330 core\n"
#endif
#endif
#include <stdlib.h>
#include "draw_provider.h"

typedef struct { GLuint program, vao; GLint src, dst; } Quad;

static inline void *lent_device(const M7OpenV1 *info) {
    const M7DrawOpenV1 *o = (const M7DrawOpenV1 *)info;
    return info && info->size >= sizeof(*o) && o->backend == QUAD_BACKEND ? o->device : NULL;
}

static inline int setting(const M7OpenV1 *info, const char *key, int fallback) {
    const char *value = m7_setting(info->settings, key);
    return value ? atoi(value) : fallback;
}

static inline void quad_close(Quad *q) {
    glDeleteProgram(q->program);
#ifndef M7_GL21
    glDeleteVertexArrays(1, &q->vao);
#endif
    *q = (Quad){0};
}

static inline int quad_open(Quad *q, void *device, const char *colour) {
    if (!device) return 0;
#ifdef M7_GL21
    const char *vertex = "#version 120\n"
        "uniform vec4 src,dst; varying vec2 uv,at;"
        "void main(){at=gl_Vertex.xy;"
#else
    const char *vertex = QUAD_GLSL
        "uniform vec4 src,dst; out vec2 uv,at;"
        "void main(){at=vec2(gl_VertexID&1,gl_VertexID>>1);"
#endif
        "uv=src.xy+src.zw*at; uv.y=1.-uv.y;"
        "gl_Position=vec4((dst.xy+dst.zw*at)*vec2(2.,-2.)+vec2(-1.,1.),0.,1.);}";
#ifdef M7_GL21
    const char *fragment[] = {"#version 120\n"
        "uniform sampler2D image; varying vec2 uv,at;"
        "void main(){vec4 c=texture2D(image,uv);", colour ? colour : "", "gl_FragColor=c;}"};
#else
    const char *fragment[] = {QUAD_GLSL
        "uniform sampler2D image; in vec2 uv,at; out vec4 c;"
        "void main(){ c=texture(image,uv);", colour ? colour : "", "}"};
#endif
    q->program = glCreateProgram();
    GLuint vs = glCreateShader(GL_VERTEX_SHADER), fs = glCreateShader(GL_FRAGMENT_SHADER);
    glShaderSource(vs, 1, &vertex, NULL);
    glShaderSource(fs, 3, fragment, NULL);
    glCompileShader(vs);
    glCompileShader(fs);
    glAttachShader(q->program, vs);
    glAttachShader(q->program, fs);
    glDeleteShader(vs);
    glDeleteShader(fs);
    glLinkProgram(q->program);
    GLint linked = 0;
    glGetProgramiv(q->program, GL_LINK_STATUS, &linked);
    if (!linked) return 0;
#ifndef M7_GL21
    glGenVertexArrays(1, &q->vao);
    if (!q->vao) return 0;
#endif
    q->src = glGetUniformLocation(q->program, "src");
    q->dst = glGetUniformLocation(q->program, "dst");
    return 1;
}

static inline void quad_draw(const Quad *q, void *context, void *view,
                      const float source[4], const float destination[4], int blend) {
    (void)context;
    if (blend) {
        glEnable(GL_BLEND);
        glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
    } else glDisable(GL_BLEND);
    glUseProgram(q->program);
#ifndef M7_GL21
    glBindVertexArray(q->vao);
#endif
    glActiveTexture(GL_TEXTURE0);
    glBindTexture(GL_TEXTURE_2D, (GLuint)(uintptr_t)view);
    glUniform4fv(q->src, 1, source);
    glUniform4fv(q->dst, 1, destination);
#ifdef M7_GL21
    glBegin(GL_TRIANGLE_STRIP);
    glVertex2f(0, 0);
    glVertex2f(1, 0);
    glVertex2f(0, 1);
    glVertex2f(1, 1);
    glEnd();
#else
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
#endif
}

#undef QUAD_BACKEND
#undef QUAD_GLSL
