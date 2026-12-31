/* Brackets in strings and comments: ( [ { */
int f(int a, char *s)
{
    char *t = "(not [closed";
    if (a > 0) { return s[a - 1]; } /* ) ] } */
    return g(a, "x)", '(');
}
