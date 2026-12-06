// A fragment stage that writes two color attachments: the vertex's color to
// the first, and half of it to the second.
in vec2 v_texture_coords;
in vec4 v_color;

layout(location = 0) out vec4 first;
layout(location = 1) out vec4 second;

void main() {
  first = v_color;
  second = v_color * 0.5;
}
