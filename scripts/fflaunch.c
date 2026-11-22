#include <fcntl.h>
#include <stdlib.h>
#include <unistd.h>

int main(void) {
    int fd = open("/dev/ttyS0.moz_log", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
    }
    setenv("LD_LIBRARY_PATH", "/lib:/usr/lib:/lib64:/usr/lib64", 1);
    setenv("HOME", "/home/user", 1);
    setenv("LIBGL_ALWAYS_SOFTWARE", "0", 1);
    setenv("MESA_LOADER_DRIVER_OVERRIDE", "virgl", 1);
    setenv("GALLIUM_DRIVER", "virgl", 1);

    execv("/bin/gl_test",
          (char *[]){ "/bin/gl_test", NULL });
    _exit(127);
}
