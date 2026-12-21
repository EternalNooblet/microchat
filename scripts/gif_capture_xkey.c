/* Minimal XTest key driver for recording the Microchat terminal capture.
 *
 * Usage:
 *   xkey text "string" [delay_ms]
 *   xkey key Return|Tab|Escape|Up|Down|F2|Page_Up|Page_Down
 *   xkey ctrl Page_Up|Page_Down
 *
 * It focuses the Alacritty window on the current DISPLAY and injects real X11
 * key press/release events through the XTEST extension.
 */
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/XKBlib.h>
#include <X11/keysym.h>
#include <X11/extensions/XTest.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static Window find_alacritty(Display *dpy) {
    Window root = DefaultRootWindow(dpy);
    Window root_ret, parent_ret, *children = NULL;
    unsigned int count = 0;
    if (!XQueryTree(dpy, root, &root_ret, &parent_ret, &children, &count)) {
        return None;
    }
    Window found = None;
    for (unsigned int i = 0; i < count; i++) {
        Window win = children[i];
        char *name = NULL;
        if (XFetchName(dpy, win, &name) && name) {
            if (strstr(name, "Microchat") || strstr(name, "microchat")) {
                found = win;
            }
            XFree(name);
        }
        if (found != None) break;
        XClassHint hint;
        if (XGetClassHint(dpy, win, &hint)) {
            if ((hint.res_name && strstr(hint.res_name, "alacritty")) ||
                (hint.res_class && strstr(hint.res_class, "Alacritty"))) {
                found = win;
            }
            if (hint.res_name) XFree(hint.res_name);
            if (hint.res_class) XFree(hint.res_class);
        }
        if (found != None) break;
    }
    if (children) XFree(children);
    return found;
}

static void tap(Display *dpy, KeySym sym, int ctrl, int shift) {
    KeyCode code = XKeysymToKeycode(dpy, sym);
    if (!code) {
        fprintf(stderr, "xkey: no keycode for keysym 0x%lx\n", (unsigned long)sym);
        return;
    }
    KeyCode ctrl_code = XKeysymToKeycode(dpy, XK_Control_L);
    KeyCode shift_code = XKeysymToKeycode(dpy, XK_Shift_L);
    if (ctrl && ctrl_code) {
        XTestFakeKeyEvent(dpy, ctrl_code, True, CurrentTime);
        XFlush(dpy);
        usleep(5000);
    }
    if (shift && shift_code) {
        XTestFakeKeyEvent(dpy, shift_code, True, CurrentTime);
        XFlush(dpy);
        usleep(5000);
    }
    XTestFakeKeyEvent(dpy, code, True, CurrentTime);
    XFlush(dpy);
    usleep(15000);
    XTestFakeKeyEvent(dpy, code, False, CurrentTime);
    XFlush(dpy);
    usleep(5000);
    if (shift && shift_code) XTestFakeKeyEvent(dpy, shift_code, False, CurrentTime);
    if (ctrl && ctrl_code) XTestFakeKeyEvent(dpy, ctrl_code, False, CurrentTime);
    XFlush(dpy);
}

static void type_char(Display *dpy, unsigned char ch) {
    KeySym sym = (KeySym)ch;
    KeyCode code = XKeysymToKeycode(dpy, sym);
    int shift = 0;
    if (code) {
        KeySym base = XkbKeycodeToKeysym(dpy, code, 0, 0);
        if (base != sym) {
            KeySym shifted = XkbKeycodeToKeysym(dpy, code, 0, 1);
            if (shifted == sym) shift = 1;
        }
    }
    tap(dpy, sym, 0, shift);
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: xkey text STRING [delay_ms] | key NAME | ctrl NAME\n");
        return 2;
    }
    Display *dpy = XOpenDisplay(NULL);
    if (!dpy) {
        fprintf(stderr, "xkey: cannot open display\n");
        return 1;
    }
    if (strcmp(argv[1], "focus") == 0) {
        Window win = find_alacritty(dpy);
        if (win == None) {
            fprintf(stderr, "xkey: Alacritty window not found\n");
            XCloseDisplay(dpy);
            return 1;
        }
        XSetInputFocus(dpy, win, RevertToParent, CurrentTime);
        XRaiseWindow(dpy, win);
        XSync(dpy, False);
        usleep(150000);
        XCloseDisplay(dpy);
        return 0;
    }

    if (strcmp(argv[1], "text") == 0) {
        if (argc < 3) {
            XCloseDisplay(dpy);
            return 2;
        }
        int delay_ms = argc > 3 ? atoi(argv[3]) : 20;
        if (delay_ms < 0) delay_ms = 0;
        const char *text = argv[2];
        for (size_t i = 0; text[i]; i++) {
            type_char(dpy, (unsigned char)text[i]);
            if (delay_ms > 0) usleep((useconds_t)delay_ms * 1000);
        }
    } else if (strcmp(argv[1], "key") == 0 && argc >= 3) {
        KeySym sym = XStringToKeysym(argv[2]);
        if (sym == NoSymbol) {
            fprintf(stderr, "xkey: unknown keysym %s\n", argv[2]);
            XCloseDisplay(dpy);
            return 2;
        }
        tap(dpy, sym, 0, 0);
    } else if (strcmp(argv[1], "ctrl") == 0 && argc >= 3) {
        KeySym sym = XStringToKeysym(argv[2]);
        if (sym == NoSymbol) {
            fprintf(stderr, "xkey: unknown keysym %s\n", argv[2]);
            XCloseDisplay(dpy);
            return 2;
        }
        tap(dpy, sym, 1, 0);
    } else {
        fprintf(stderr, "xkey: bad arguments\n");
        XCloseDisplay(dpy);
        return 2;
    }
    XSync(dpy, False);
    XCloseDisplay(dpy);
    return 0;
}
