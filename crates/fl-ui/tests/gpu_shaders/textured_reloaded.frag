// textured.frag as it might be after an edit: its block gains a matrix
// before the float, and it samples one texture where it sampled two.
uniform FragInfo {
  vec4 tint;
  mat4 warp;
  float exposure;
}
frag_info;

uniform sampler2D base_color;

in vec2 v_texture_coords;
in vec4 v_color;

out vec4 frag_color;

void main() {
  vec4 base = texture(base_color, (frag_info.warp * vec4(v_texture_coords, 0.0, 1.0)).xy);
  frag_color = vec4(base.rgb * frag_info.exposure, base.a) * frag_info.tint * v_color;
}
