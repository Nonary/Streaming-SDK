#pragma once
// Optional OpenGL 3.3 helper for the draw examples. No SDK runtime symbols.
#define GL_GLEXT_PROTOTYPES
#include <GL/gl.h>
#include <stdlib.h>
#include "draw_provider.h"

typedef struct { GLuint program, vao; GLint src, dst; } Quad;

static inline void *lent_device(const M7OpenV1 *info) {
    const M7DrawOpenV1 *o = (const M7DrawOpenV1 *)info;
    return info && info->size >= sizeof(*o) && o->backend == M7_DRAW_OPENGL ? o->device : NULL;
}

static inline int setting(const M7OpenV1 *info, const char *key, int fallback) {
    const char *value = m7_setting(info->settings, key);
    return value ? atoi(value) : fallback;
}

static inline void quad_close(Quad *q) {
    glDeleteProgram(q->program);
    glDeleteVertexArrays(1, &q->vao);
    *q = (Quad){0};
}

static inline int quad_open(Quad *q, void *device, const char *colour) {
    if (!device) return 0;
    const char *vertex = "#version 330 core\n"
        "uniform vec4 src,dst; out vec2 uv,at;"
        "void main(){at=vec2(gl_VertexID&1,gl_VertexID>>1);"
        "uv=src.xy+src.zw*at; uv.y=1.-uv.y;"
        "gl_Position=vec4((dst.xy+dst.zw*at)*vec2(2.,-2.)+vec2(-1.,1.),0.,1.);}";
    const char *fragment[] = {"#version 330 core\n"
        "uniform sampler2D image; in vec2 uv,at; out vec4 c;"
        "void main(){ c=texture(image,uv);", colour ? colour : "", "}"};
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
    glGenVertexArrays(1, &q->vao);
    q->src = glGetUniformLocation(q->program, "src");
    q->dst = glGetUniformLocation(q->program, "dst");
    return q->vao != 0;
}

static inline void quad_draw(const Quad *q, void *context, void *view,
                      const float source[4], const float destination[4], int blend) {
    (void)context;
    if (blend) {
        glEnable(GL_BLEND);
        glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
    } else glDisable(GL_BLEND);
    glUseProgram(q->program);
    glBindVertexArray(q->vao);
    glActiveTexture(GL_TEXTURE0);
    glBindTexture(GL_TEXTURE_2D, (GLuint)(uintptr_t)view);
    glUniform4fv(q->src, 1, source);
    glUniform4fv(q->dst, 1, destination);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
}
