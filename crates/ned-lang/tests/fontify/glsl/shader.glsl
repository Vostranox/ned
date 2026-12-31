#version 450
// It's a comment with an apostrophe.
#if 0
Prose kept out of the build: don't parse it.
#endif
#define SCALE 2.0 /* a block comment */
uniform float time; // the time
void main() {
    gl_FragColor = vec4(SCALE * time); /* done */
}
