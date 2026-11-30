#version 460 core
#include <flutter/runtime_effect.glsl>

// fl-engine's fragment_shader test program. Uniforms whose std140 layout is
// not their Dart float order -- a vec3 that pads to four, an array of vec3s,
// a mat3 whose columns pad -- and a color that varies smoothly with
// FlutterFragCoord(), so a frame says where each fragment thought it was
// without an edge that two rasterizers would put a pixel apart.
uniform vec2 uSize;
uniform float uPhase;
uniform vec3 uTint;
uniform vec3 uBands[2];
uniform mat3 uWarp;

out vec4 fragColor;

void main() {
  vec2 p = FlutterFragCoord().xy / uSize;
  vec2 q = (uWarp * vec3(p, 1.0)).xy;
  float a = 0.5 + 0.5 * sin(q.x * 6.2831853 + uPhase);
  float b = 0.5 + 0.5 * cos(q.y * 6.2831853);
  vec3 c = mix(uBands[0], uBands[1], a) * uTint + vec3(0.0, 0.0, 0.35 * b);
  fragColor = vec4(clamp(c, 0.0, 1.0), 1.0);
}
