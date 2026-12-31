// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder
#ifndef MONITOR_BRIDGE_H
#define MONITOR_BRIDGE_H
#include <stdbool.h>
#include <TargetConditionals.h>
char *monitor_request(const char *input);
void monitor_free(char *result);
#if TARGET_OS_OSX
bool monitor_updates(bool check);
#endif
#endif
