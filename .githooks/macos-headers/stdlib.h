/* Stand-in for the SDK header, for a clippy check from Linux only. */
#pragma once
#include <stddef.h>
void abort(void);
void *malloc(size_t);
void free(void *);
