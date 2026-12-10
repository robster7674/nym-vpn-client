//go:build freebsd

/* SPDX-License-Identifier: Apache-2.0
 *
 * Copyright (C) 2026 Nym Technologies SA <contact@nymtech.net>. All Rights Reserved.
 */

package main

import (
	"fmt"
	"unsafe"

	"golang.org/x/sys/unix"
)

// _TUNSIFHEAD is _IOW('t', 96, int) from <net/if_tun.h>.
const _TUNSIFHEAD = 0x80047460

// prepareTunFd puts a FreeBSD tun device that was created outside wireguard-go into IFHEAD mode.
//
// wireguard-go's tun_freebsd.go reads and writes every packet with a 4-byte address family
// header in front of it. Its CreateTUN enables IFHEAD mode, but CreateTUNFromFile does not, so a
// tun device opened elsewhere (here by the Rust daemon) carries packets without that header and
// every packet ends up shifted by 4 bytes in both directions.
//
// It also makes the descriptor non-blocking, so that Go reads it through the poller. A blocking
// read cannot be interrupted: on close the reader stays inside read(2) and keeps the device open,
// and wireguard-go's tunDestroy then waits for it for good, so wgTurnOff never returns.
func prepareTunFd(fd int) error {
	if err := unix.SetNonblock(fd, true); err != nil {
		return fmt.Errorf("unable to make the tun non-blocking: %w", err)
	}
	ifheadmode := 1
	_, _, errno := unix.Syscall(unix.SYS_IOCTL, uintptr(fd), _TUNSIFHEAD, uintptr(unsafe.Pointer(&ifheadmode)))
	if errno != 0 {
		return fmt.Errorf("unable to put tun into IFHEAD mode: %w", errno)
	}
	return nil
}
