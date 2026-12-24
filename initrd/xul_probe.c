// Spec probe: can the guest loader load libxul at all? If XPCOM's
// dlopen would fail, this prints ld.so's own reason.
#include <stdio.h>
#include <dlfcn.h>
int main(void) {
    void *h = dlopen("/usr/lib/firefox/libxul.so", RTLD_LAZY);
    if (!h) {
        printf("XUL_DLOPEN_FAIL %s\n", dlerror());
        return 1;
    }
    printf("XUL_DLOPEN_OK\n");
    dlclose(h);
    printf("XULPROBE_OK\n");
    return 0;
}
