// A vertex stage with a uniform block and three inputs: a bundle fixture.
uniform FrameInfo {
  mat4 mvp;
  vec4 color;
}
frame_info;

in vec3 position;
in vec2 texture_coords;
in vec4 color;

out vec2 v_texture_coords;
out vec4 v_color;

void main() {
  v_texture_coords = texture_coords;
  v_color = color * frame_info.color;
  gl_Position = frame_info.mvp * vec4(position, 1.0);
}
