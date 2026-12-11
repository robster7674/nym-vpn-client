//go:build (darwin || linux) && !android && !ios

/* SPDX-License-Identifier: Apache-2.0
 *
 * Copyright (C) 2026 Nym Technologies SA <contact@nymtech.net>. All Rights Reserved.
 */

package main

// prepareTunFd has nothing to do on this platform. See tun_prepare_freebsd.go.
func prepareTunFd(fd int) error {
	return nil
}
