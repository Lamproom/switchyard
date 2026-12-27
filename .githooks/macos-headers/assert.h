/* Stand-in for the SDK header, for a clippy check from Linux only. Without
 * it clang falls through to the build machine's glibc assert.h, which on a
 * multiarch Debian or Ubuntu (the Switchyard image) cannot find its bits/. */
#pragma once
#define assert(x) ((void)0)
