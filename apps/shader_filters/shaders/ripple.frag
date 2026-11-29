#version 460 core
#include <flutter/runtime_effect.glsl>

// fl-engine's shader_filters test program, run as ImageFilter.shader. The
// engine writes the input's size over uSize; the rest are the app's. The
// wave's period is a fraction of the input's height, so a frame says how
// large the input was, as well as where each fragment thought it was.
uniform vec2 uSize;
uniform float uWave;
uniform vec3 uTint;
uniform sampler2D uInput;

out vec4 fragColor;

void main() {
  vec2 uv = FlutterFragCoord().xy / uSize;
  uv.x += sin(uv.y * 25.0) * uWave;
  vec4 c = texture(uInput, uv);
  fragColor = vec4(c.rgb * uTint, c.a);
}
