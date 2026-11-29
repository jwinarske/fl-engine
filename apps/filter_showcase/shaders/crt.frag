#version 460 core
#include <flutter/runtime_effect.glsl>

// An old tube: the picture bulges, scanlines darken every other row, a
// brighter band rolls down with uTime and the corners fall off.
uniform vec2 uSize;
uniform float uTime;
uniform sampler2D uInput;

out vec4 fragColor;

void main() {
  vec2 uv = FlutterFragCoord().xy / uSize;
  vec2 c = uv * 2.0 - 1.0;
  c *= 1.0 + 0.12 * dot(c, c);
  uv = c * 0.5 + 0.5;
  vec4 col = texture(uInput, uv);
  float inside = step(0.0, uv.x) * step(uv.x, 1.0) * step(0.0, uv.y) * step(uv.y, 1.0);
  float scan = 0.78 + 0.22 * sin(uv.y * uSize.y * 3.14159);
  float band = 1.0 + 0.25 * smoothstep(0.08, 0.0, abs(fract(uv.y - uTime * 0.25) - 0.5));
  float vignette = smoothstep(1.6, 0.6, length(c));
  vec3 rgb = col.rgb * scan * band * vignette * vec3(0.9, 1.05, 0.9);
  fragColor = vec4(rgb * inside, 1.0);
}
