#version 460 core
#include <flutter/runtime_effect.glsl>

// apps/fragment_images's samples.frag, written with what naga does not read
// as glslang does: a helper taking sampler2D, nested through another, a
// const in parameter, a global initialized from a uniform, and a uniform
// array's length(). It draws the same frame.
uniform vec2 uSize;
uniform vec2 uScale;
uniform vec2 uOffset;
uniform float uBlend;
uniform sampler2D uFirst;
uniform sampler2D uSecond;

float gBlend = uBlend;
vec2 gScaleOffset[2] = vec2[2](uScale, uOffset);

out vec4 fragColor;

vec4 at(sampler2D tex, const in vec2 uv) {
  return texture(tex, uv);
}

vec4 moved(sampler2D tex, vec2 p) {
  return at(tex, p * gScaleOffset[0] + gScaleOffset[gScaleOffset.length() - 1]);
}

void main() {
  vec2 p = FlutterFragCoord().xy / uSize;
  vec4 a = moved(uFirst, p);
  vec4 b = at(uSecond, p);
  fragColor = mix(a, b, gBlend);
}
