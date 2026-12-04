// A fragment stage with a uniform block: one color.
uniform TintInfo {
  vec4 color;
}
tint;

out vec4 frag_color;

void main() {
  frag_color = tint.color;
}
