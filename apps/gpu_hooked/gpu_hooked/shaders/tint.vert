// A vertex stage with a uniform block: clip space from a matrix.
#include <impeller/types.glsl>
#include <shaders/tint.glsl>  // the shared half constant

uniform FrameInfo {
  mat4 mvp;
}
frame_info;

in vec2 position;

void main() {
  gl_Position = frame_info.mvp * vec4(position, 0.0, kOpaque);
}
