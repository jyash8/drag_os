/* kms_mouse.h -- mouse decoding shared by login(1)'s KMS backend and
 * initrd/login_kms_probe.c (which includes this file as
 * "../userspace/login/kms_mouse.h").
 *
 * Two wire formats are decoded:
 *
 *  1. DragOS evdev records. /dev/input/mice (and /dev/input/eventN) serve
 *     24-byte struct input_event records -- the kernel's
 *     drivers::keyboard::InputEvent, #[repr(C)], little-endian:
 *
 *        u64 time_sec; u64 time_usec; u16 type; u16 code; i32 value;
 *
 *     A USB tablet pushes EV_ABS ABS_X/ABS_Y (one axis per record, device
 *     units 0..absmax) plus compatibility EV_REL deltas and EV_KEY
 *     BTN_LEFT/RIGHT/MIDDLE; a relative mouse pushes only EV_REL and
 *     EV_KEY. EV_SYN/SYN_REPORT frames the report and is ignored here.
 *
 *  2. PS/2 mouse packets (real Linux /dev/input/mice): 3 bytes
 *     [flags dx dy] or 4 bytes [flags dx dy dz]. flags bit 3 is the sync
 *     marker; bits 0/1/2 are left/right/middle. dx/dy are signed bytes,
 *     Y positive UP (inverted here for screen coordinates). The 4th byte
 *     (wheel/Z) is ignored.
 *
 * All functions are `static` so each program compiles its own copy; the
 * probe unit-tests exactly the code login(1) runs.
 */
#pragma once

// Decoded event kinds (outputs of kms_mouse_decode_evdev).
#define KMS_MOUSE_REL 0 // relative motion: a = axis (0=X, 1=Y), b = pixels
#define KMS_MOUSE_ABS 1 // absolute motion: a = axis (0=X, 1=Y), b = device units
#define KMS_MOUSE_BTN 2 // button state:   a = button code,   b = 0 up / 1 down / 2 repeat

// linux/input.h event types and codes used by the decoders.
#define KMS_EV_SYN 0
#define KMS_EV_KEY 1
#define KMS_EV_REL 2
#define KMS_EV_ABS 3
#define KMS_AXIS_X 0
#define KMS_AXIS_Y 1
#define KMS_BTN_LEFT 0x110  /* 272 */
#define KMS_BTN_RIGHT 0x111 /* 273 */
#define KMS_BTN_MIDDLE 0x112 /* 274 */

// Decode one 24-byte evdev record into an abstract pointer event.
// Returns 1 and fills *kind/*a/*b for EV_REL x/y, EV_ABS x/y and
// EV_KEY BTN_LEFT/RIGHT/MIDDLE; returns 0 for everything else (EV_SYN,
// wheel, other axes/codes) so the caller simply ignores it.
static int kms_mouse_decode_evdev(const unsigned char *rec, int *kind, int *a,
                                  int *b) {
    unsigned type = (unsigned)rec[16] | ((unsigned)rec[17] << 8);
    unsigned code = (unsigned)rec[18] | ((unsigned)rec[19] << 8);
    int value = (int)((unsigned)rec[20] | ((unsigned)rec[21] << 8) |
                      ((unsigned)rec[22] << 16) | ((unsigned)rec[23] << 24));
    switch (type) {
    case KMS_EV_REL:
        if (code == KMS_AXIS_X || code == KMS_AXIS_Y) {
            *kind = KMS_MOUSE_REL;
            *a = (int)code;
            *b = value;
            return 1;
        }
        return 0; // REL_WHEEL etc.
    case KMS_EV_ABS:
        if (code == KMS_AXIS_X || code == KMS_AXIS_Y) {
            *kind = KMS_MOUSE_ABS;
            *a = (int)code;
            *b = value;
            return 1;
        }
        return 0;
    case KMS_EV_KEY:
        if (code == KMS_BTN_LEFT || code == KMS_BTN_RIGHT ||
            code == KMS_BTN_MIDDLE) {
            *kind = KMS_MOUSE_BTN;
            *a = (int)code;
            *b = value;
            return 1;
        }
        return 0; // keyboard keys are not pointer buttons
    default:
        return 0; // EV_SYN and unknown types
    }
}

// Decode one PS/2 mouse packet: 3 bytes [flags dx dy] or 4 bytes
// [flags dx dy dz]. Returns 1 and fills *dx/*dy (pixel deltas, Y already
// inverted for screen coordinates) and *buttons (bit 0 left, 1 right,
// 2 middle) when the packet carries the sync marker; returns 0 for a
// short or marker-less buffer. Overflow-truncated deltas are taken as
// sent (sign-extended byte): a login cursor tolerates the truncation.
static int kms_mouse_decode_ps2(const unsigned char *pkt, int len, int *dx,
                                int *dy, int *buttons) {
    if (len != 3 && len != 4)
        return 0;
    unsigned flags = pkt[0];
    if ((flags & 0x08) == 0)
        return 0; // no sync marker: not a complete packet
    *dx = (int)(signed char)pkt[1];
    *dy = -(int)(signed char)pkt[2]; // PS/2 Y is up-positive
    *buttons = (flags & 0x01 ? 1 : 0) | (flags & 0x02 ? 2 : 0) |
               (flags & 0x04 ? 4 : 0);
    return 1;
}

// Map an absolute device coordinate (0..vmax) onto a screen axis of
// `screen` pixels. Clamped to [0, screen-1]; a non-positive vmax or
// screen maps to 0.
static int kms_mouse_scale(int v, int vmax, int screen) {
    if (vmax <= 0 || screen <= 0)
        return 0;
    if (v < 0)
        v = 0;
    if (v > vmax)
        v = vmax;
    long r = (long)v * screen / vmax;
    if (r >= screen)
        r = screen - 1;
    return (int)r;
}

// Cursor state fed by the decoders above. Shared so the probe exercises
// the same motion/button logic login(1) runs.
typedef struct {
    int x, y;       // cursor position in pixels, always clamped in-bounds
    int w, h;       // screen size
    int abs_mode;   // 1: ABS events position the cursor (tablet), 0: REL
    int absmax_x;   // ABS_X device maximum (0 = unknown)
    int absmax_y;   // ABS_Y device maximum
    int left_down;  // left button currently pressed
} kms_cursor_t;

static void kms_cursor_init(kms_cursor_t *c, int w, int h) {
    c->x = w / 2;
    c->y = h / 2;
    c->w = w;
    c->h = h;
    c->abs_mode = 0;
    c->absmax_x = 0;
    c->absmax_y = 0;
    c->left_down = 0;
}

static void kms_cursor_clamp(kms_cursor_t *c) {
    if (c->x < 0)
        c->x = 0;
    if (c->x >= c->w)
        c->x = c->w - 1;
    if (c->y < 0)
        c->y = 0;
    if (c->y >= c->h)
        c->y = c->h - 1;
}

// Apply one decoded event (kind/a/b from kms_mouse_decode_evdev). Absolute
// events latch abs_mode on, after which compatibility REL deltas are
// ignored (a tablet sends both; applying both would double the motion).
// Returns 1 exactly on a left-button PRESS edge (a click), 0 otherwise.
static int kms_cursor_event(kms_cursor_t *c, int kind, int a, int b) {
    switch (kind) {
    case KMS_MOUSE_REL:
        if (c->abs_mode)
            return 0;
        if (a == KMS_AXIS_X)
            c->x += b;
        else
            c->y += b;
        kms_cursor_clamp(c);
        return 0;
    case KMS_MOUSE_ABS:
        c->abs_mode = 1;
        if (a == KMS_AXIS_X)
            c->x = kms_mouse_scale(b, c->absmax_x, c->w);
        else
            c->y = kms_mouse_scale(b, c->absmax_y, c->h);
        kms_cursor_clamp(c);
        return 0;
    case KMS_MOUSE_BTN:
        if (a != KMS_BTN_LEFT)
            return 0;
        {
            int pressed = (b == 1);
            int edge = pressed && !c->left_down;
            c->left_down = pressed;
            return edge;
        }
    default:
        return 0;
    }
}

// Apply one PS/2 packet (dx/dy/buttons from kms_mouse_decode_ps2).
// Returns 1 exactly on a left-button PRESS edge.
static int kms_cursor_ps2(kms_cursor_t *c, int dx, int dy, int buttons) {
    c->x += dx;
    c->y += dy;
    kms_cursor_clamp(c);
    int pressed = (buttons & 1) != 0;
    int edge = pressed && !c->left_down;
    c->left_down = pressed;
    return edge;
}