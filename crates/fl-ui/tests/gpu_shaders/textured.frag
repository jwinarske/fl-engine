// A fragment stage with a uniform block, an array in it, and two textures.
uniform FragInfo {
  vec4 tint;
  float exposure;
  vec3 lights[2];
}
frag_info;

uniform sampler2D base_color;
uniform sampler2D detail;

in vec2 v_texture_coords;
in vec4 v_color;

out vec4 frag_color;

void main() {
  vec4 base = texture(base_color, v_texture_coords);
  vec4 fine = texture(detail, v_texture_coords * 4.0);
  vec3 lit = base.rgb * (frag_info.lights[0] + frag_info.lights[1]);
  frag_color = vec4(lit * fine.rgb * frag_info.exposure, base.a) * frag_info.tint * v_color;
}
