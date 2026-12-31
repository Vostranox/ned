/* sample.c -- language-layer probe for ned (C, bsd style, offset 4) */
#include <stdio.h>
#include <stdlib.h>
#include "local.h"

#define MAX_ITEMS 64
#define SQUARE(x) ((x) * (x))
#define LOG(fmt, ...) \
    fprintf(stderr, fmt, __VA_ARGS__)

/*
 * A multi-line block comment
 * with leading stars.
 */
typedef struct node
{
    int value;
    struct node *next;
    char name[32];
} node_t;

enum color
{
    RED,
    GREEN = 2,
    BLUE
};

union number
{
    int i;
    float f;
};

static const char *greeting = "hello, \"world\"\n";
static const char quote = '\'';
static int table[3][2] = {
    {1, 2},
    {3, 4},
    {5, 6},
};

// line comment before a function: café naïve 中文字符 mixed_ident
static int add(int a, int b)
{
    return a + b;
}

int
compute_sum(const int *values, size_t count,
            int bias)
{
    int sum = 0;
    for (size_t i = 0; i < count; i++)
    {
        if (values[i] < 0)
            continue;
        else if (values[i] > 1000)
        {
            sum += 1000;
        }
        else
        {
            sum += values[i];
        }
    }

    while (sum > 100000)
        sum /= 2;

    do
    {
        sum--;
    } while (sum % 7 != 0);

    switch (bias)
    {
    case 0:
        break;
    case 1:
    {
        int tmp = SQUARE(bias);
        sum += tmp;
        break;
    }
    default:
        sum += bias;
    }

    return (sum > 0 && bias >= 0)
        ? sum
        : -sum;
}

static void print_list(const node_t *head)
{
    const node_t *n = head;
    while (n != NULL) {
        printf("%d (%s)\n", n->value,
               n->name);
        n = n->next;
    }
}

int main(int argc, char **argv)
{
    int values[MAX_ITEMS] = {0};
    int result = compute_sum(values, MAX_ITEMS,
                             argc > 1 ? atoi(argv[1]) : 0);

#ifdef DEBUG
    LOG("result=%d\n", result);
#endif

    if (result == 0) {
        goto done;
    }

    result = add(result,
                 add(1, 2));

done:
    printf("%s %c %d\n", greeting, quote, result); // trailing comment
    return 0;
}
