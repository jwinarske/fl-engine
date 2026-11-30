#version 460 core
#include <flutter/runtime_effect.glsl>

// Each block of uBlock pixels takes the color at its center.
uniform vec2 uSize;
uniform float uBlock;
uniform sampler2D uInput;

out vec4 fragColor;

// Where to read p from, kept a pixel and a half inside the input, whose
// outermost pixels are its edge's anti-aliasing.
vec2 at(vec2 p) {
  return clamp(p, vec2(1.5), uSize - 1.5) / uSize;
}

void main() {
  vec2 cell = (floor(FlutterFragCoord().xy / uBlock) + 0.5) * uBlock;
  fragColor = texture(uInput, at(cell));
}
