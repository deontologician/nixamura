/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Included ahead of every source file of a program built for linking into
 * the image (nix/bitcode.nix). It sends the program's writable data to two
 * sections of its own, which the kernel's linker script gathers into the
 * range that kernel/nixamura/pdata.c copies for each address space.
 * Constants stay where they are: they can be shared.
 */
#pragma clang section bss = ".nxm_pbss" data = ".nxm_pdata"
