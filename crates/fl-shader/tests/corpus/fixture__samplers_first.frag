#version 460 core
#include <flutter/runtime_effect.glsl>

// A sampler declared before any float uniform: impellerc binds it at 64,
// so the uniform block, which takes the place of its first member, is at
// 65 and the second sampler at 66.
uniform sampler2D uFirst;
uniform vec2 uSize;
uniform sampler2D uSecond;
uniform float uMix;

out vec4 fragColor;

void main() {
  vec2 uv = FlutterFragCoord().xy / uSize;
  fragColor = mix(texture(uFirst, uv), texture(uSecond, uv), uMix);
}
