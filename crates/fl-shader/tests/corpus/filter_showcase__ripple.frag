#version 460 core
#include <flutter/runtime_effect.glsl>

// Rings spreading from the middle, as on water. The engine writes the
// input's size over uSize.
uniform vec2 uSize;
uniform float uTime;
uniform sampler2D uInput;

out vec4 fragColor;

// Where to read p from, kept a pixel and a half inside the input, whose
// outermost pixels are its edge's anti-aliasing.
vec2 at(vec2 p) {
  return clamp(p, vec2(1.5), uSize - 1.5) / uSize;
}

void main() {
  vec2 p = FlutterFragCoord().xy;
  vec2 c = p - uSize * 0.5;
  float d = length(c) / uSize.y;
  float fade = smoothstep(0.75, 0.05, d);
  float wave = sin(d * 60.0 - uTime * 6.0) * 6.0 * fade;
  vec2 dir = c / max(length(c), 1.0);
  fragColor = texture(uInput, at(p + dir * wave));
}
