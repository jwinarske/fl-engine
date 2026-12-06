// A fragment stage whose output is three components: red, green and blue of
// the vertex's color, and no alpha.
in vec2 v_texture_coords;
in vec4 v_color;

out vec3 frag_color;

void main() {
  frag_color = v_color.rgb;
}
