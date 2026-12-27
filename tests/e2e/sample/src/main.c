#include <stdio.h>

#include "util.h"

#ifndef GREETING
#error "GREETING must be defined on the command line"
#endif

int main(void)
{
    char msg[] = GREETING;
    shout(msg);
    printf("%s\n", msg);
    printf("add(2, 3) = %d\n", add(2, 3));
    printf("fib(20) = %d\n", fib(20));
    printf("circle_area(2) = %.3f\n", circle_area(2.0));
    return 0;
}
