// A fragment stage that samples a cube along the direction its block gives.
uniform CubeInfo {
  vec4 direction;
}
cube_info;

uniform samplerCube environment;

in vec2 v_texture_coords;
in vec4 v_color;

out vec4 frag_color;

void main() {
  frag_color = texture(environment, cube_info.direction.xyz) * v_color;
}
