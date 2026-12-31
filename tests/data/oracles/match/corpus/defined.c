int a(void)
{
    return 1;
}

#if defined(DEBUG) && X
int b;
#endif

int c(void)
{
    return 2;
}
