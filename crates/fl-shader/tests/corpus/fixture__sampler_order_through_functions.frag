#version 460 core
#include <flutter/runtime_effect.glsl>

// Three samplers, declared a, b, c but first used c, a, b: the c and a
// through a helper, b directly. impellerc lists them in that first-use
// order and binds them in declaration order.
uniform vec2 uSize;
uniform sampler2D uA;
uniform sampler2D uB;
uniform sampler2D uC;

out vec4 fragColor;

vec4 tint(sampler2D image, vec2 uv, float k) {
  return texture(image, uv) * k;
}

void main() {
  vec2 uv = FlutterFragCoord().xy / uSize;
  vec4 c = tint(uC, uv, 0.5);
  vec4 a = tint(uA, uv, 0.25);
  fragColor = c + a + texture(uB, uv);
}
