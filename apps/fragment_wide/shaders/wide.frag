#version 460 core
#include <flutter/runtime_effect.glsl>

// fl-engine's fragment_wide test program: 72 floats of uniforms, past the
// 52 a draw's material block holds, and an image. Seventeen bands across,
// each its own color from the array and blended with the image by that
// color's alpha, so a float that does not arrive is a band that is wrong.
uniform vec2 uSize;
uniform vec4 uBands[17];
uniform sampler2D uImage;

out vec4 fragColor;

void main() {
  vec2 p = FlutterFragCoord().xy / uSize;
  int band = clamp(int(p.x * 17.0), 0, 16);
  vec4 c = uBands[band];
  vec4 t = texture(uImage, p);
  fragColor = vec4(mix(c.rgb, t.rgb, c.a), 1.0);
}
