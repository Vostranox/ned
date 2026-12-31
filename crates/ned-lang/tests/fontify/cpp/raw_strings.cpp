const char* shader = R"x(
void main() {
    // not a comment: inside the raw string
    gl_FragColor = vec4(1.0, "quoted");
}
)x";
auto json = R"({"a": "b", "c": [1, 2]})";
auto prefixed = u8R"delim(with "quotes" and \ a backslash)delim";
auto empty = R"()";
int after = 0; // a comment after the raw strings
