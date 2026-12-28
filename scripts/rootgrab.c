/* Writes the root pixmap (the wallpaper, without windows) as raw BGR0 frames to stdout.
   Build: cc -O2 -o target/rootgrab scripts/rootgrab.c -lX11 -lXext   Usage: rootgrab FPS SECONDS */
#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XShm.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ipc.h>
#include <sys/shm.h>
#include <time.h>

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    double fps = atof(argv[1]), secs = atof(argv[2]);
    Display *d = XOpenDisplay(NULL);
    if (!d || fps <= 0) return 1;
    int s = DefaultScreen(d), w = DisplayWidth(d, s), h = DisplayHeight(d, s);
    Window root = RootWindow(d, s);
    Atom prop = XInternAtom(d, "_XROOTPMAP_ID", False);
    XShmSegmentInfo si;
    XImage *im = XShmCreateImage(d, DefaultVisual(d, s), DefaultDepth(d, s), ZPixmap, NULL, &si, w, h);
    if (!im || im->bytes_per_line != 4 * w) return 1;
    si.shmid = shmget(IPC_PRIVATE, (size_t)im->bytes_per_line * h, IPC_CREAT | 0600);
    if (si.shmid < 0) return 1;
    si.shmaddr = im->data = shmat(si.shmid, 0, 0);
    si.readOnly = False;
    XShmAttach(d, &si);
    XSync(d, False);
    shmctl(si.shmid, IPC_RMID, 0);
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    long n = (long)(fps * secs);
    for (long k = 0; k < n; k++) {
        Atom type;
        int fmt;
        unsigned long items, left;
        unsigned char *v = NULL;
        if (XGetWindowProperty(d, root, prop, 0, 1, False, XA_PIXMAP, &type, &fmt, &items, &left, &v) == Success && items == 1)
            XShmGetImage(d, *(Pixmap *)v, im, 0, 0, AllPlanes);
        if (v) XFree(v);
        if (fwrite(im->data, 4 * (size_t)w, h, stdout) != (size_t)h) return 1;
        t.tv_nsec += (long)(1e9 / fps);
        if (t.tv_nsec >= 1000000000L) t.tv_sec++, t.tv_nsec -= 1000000000L;
        clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &t, NULL);
    }
    return 0;
}
