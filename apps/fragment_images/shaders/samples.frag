#version 460 core
#include <flutter/runtime_effect.glsl>

// fl-engine's fragment_images test program. Two images, each sampled at a
// coordinate the floats move, so one frame shows a magnified image at
// nearest and linear filtering, a minified one from its base level and from
// its mip chain, and the edge clamp outside the unit square.
uniform vec2 uSize;
uniform vec2 uScale;
uniform vec2 uOffset;
uniform float uBlend;
uniform sampler2D uFirst;
uniform sampler2D uSecond;

out vec4 fragColor;

void main() {
  vec2 p = FlutterFragCoord().xy / uSize;
  vec4 a = texture(uFirst, p * uScale + uOffset);
  vec4 b = texture(uSecond, p);
  fragColor = mix(a, b, uBlend);
}
