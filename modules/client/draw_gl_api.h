#pragma once
// SDL's OpenGL renderer uses the 2.1 profile on macOS, even on systems that
// offer 4.1 for standalone core contexts. Keep the profile explicit so a
// desktop 3.3 plugin is never handed a legacy or ES context.
#if defined(__APPLE__) && !defined(M7_GL_CORE) && !defined(M7_GL21)
#define M7_GL21 1
#endif
#if defined(__ANDROID__) || defined(M7_GLES)
#define M7_GL_ES 1
#include <GLES3/gl3.h>
#define M7_GL_SHADER "#version 300 es\nprecision highp float;\n"
#else
#define M7_GL_ES 0
#ifdef __APPLE__
#ifndef GL_SILENCE_DEPRECATION
#define GL_SILENCE_DEPRECATION
#endif
#ifdef M7_GL21
#include <OpenGL/gl.h>
#include <OpenGL/glext.h>
#else
#include <OpenGL/gl3.h>
#endif
#else
#define GL_GLEXT_PROTOTYPES
#include <GL/gl.h>
#endif
#ifdef M7_GL21
#define M7_GL_SHADER "#version 120\n"
#else
#define M7_GL_SHADER "#version 330 core\n"
#endif
#endif

#ifdef M7_GL21
// EXT_framebuffer_object has one binding for drawing and reading. The
// compatibility path never needs different bindings or a framebuffer blit.
#define M7_DRAW_FBO GL_FRAMEBUFFER_EXT
#define M7_READ_FBO GL_FRAMEBUFFER_EXT
#define M7_FBO GL_FRAMEBUFFER_EXT
#define M7_DRAW_BINDING GL_FRAMEBUFFER_BINDING_EXT
#define M7_READ_BINDING GL_FRAMEBUFFER_BINDING_EXT
#define M7_COMPLETE GL_FRAMEBUFFER_COMPLETE_EXT
#define M7_COLOR GL_COLOR_ATTACHMENT0_EXT
#define glBindFramebuffer glBindFramebufferEXT
#define glGenFramebuffers glGenFramebuffersEXT
#define glDeleteFramebuffers glDeleteFramebuffersEXT
#define glCheckFramebufferStatus glCheckFramebufferStatusEXT
#define glFramebufferTexture2D glFramebufferTexture2DEXT
#else
#define M7_DRAW_FBO GL_DRAW_FRAMEBUFFER
#define M7_READ_FBO GL_READ_FRAMEBUFFER
#define M7_FBO GL_FRAMEBUFFER
#define M7_DRAW_BINDING GL_DRAW_FRAMEBUFFER_BINDING
#define M7_READ_BINDING GL_READ_FRAMEBUFFER_BINDING
#define M7_COMPLETE GL_FRAMEBUFFER_COMPLETE
#define M7_COLOR GL_COLOR_ATTACHMENT0
#endif

// No GPU measurements on platforms without core timestamp queries.
#if !M7_GL_ES && defined(GL_TIMESTAMP) && !defined(__APPLE__) && !defined(M7_GL21)
#define M7_GL_TIMERS 1
#else
#define M7_GL_TIMERS 0
#endif
