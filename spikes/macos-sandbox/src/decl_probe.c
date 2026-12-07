/* Records how the SDK declares sandbox_init: compile and link diagnostics are evidence only. */
#include <sandbox.h>
#include <stdio.h>

int main(void) {
    char *err = NULL;
    int rc = sandbox_init("(version 1)\n(deny default\n", 0, &err); /* malformed on purpose */
    printf("rc=%d\n", rc);
    if (err) sandbox_free_error(err);
    return 0;
}
