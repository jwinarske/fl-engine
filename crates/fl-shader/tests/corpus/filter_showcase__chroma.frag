#version 460 core
#include <flutter/runtime_effect.glsl>

// Red, green and blue read from three places, as a cheap lens splits them,
// the split swinging round with uTime.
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
  vec2 c = p / uSize - 0.5;
  vec2 o = vec2(cos(uTime), sin(uTime)) * (4.0 + 10.0 * length(c));
  vec4 r = texture(uInput, at(p + o));
  vec4 g = texture(uInput, at(p));
  vec4 b = texture(uInput, at(p - o));
  fragColor = vec4(r.r, g.g, b.b, max(max(r.a, g.a), b.a));
}
