// A vertex stage that reads a position once a vertex, and an offset and a
// color once an instance.
uniform FrameInfo {
  mat4 mvp;
  vec4 color;
}
frame_info;

in vec2 position;
in vec2 offset;
in vec4 color;

out vec2 v_texture_coords;
out vec4 v_color;

void main() {
  v_texture_coords = vec2(0.0);
  v_color = color * frame_info.color;
  gl_Position = frame_info.mvp * vec4(position + offset, 0.0, 1.0);
}
