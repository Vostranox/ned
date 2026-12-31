// Raw strings and literals holding text that is not ASCII: the scan steps over whole characters.
auto japanese = R"d(「日本」"x and ")d";
auto accented = R"(é"è)";
const char* s = "naïve \"quoted\" ünïcode"; // déjà vu, in a comment
auto joined = "first line"
              "second « line »"; // after the concatenation
int after_utf8 = 0; // 日本語のコメント
