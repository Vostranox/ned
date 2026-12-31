// Digit separators (C++14): punctuation between digits, never a char's quote.
int million = 1'000'000;
long mask = 0xFF'FF'00'00;
auto bits = 0b1010'0101;
double ratio = 1'234.5;
// A comment below the separators keeps its face.
const char* label = "after 1'000"; // and a comment
char c = 'x';
char quote = '\'';
auto wide = u8'a';
