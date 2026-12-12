# SPDX-License-Identifier: GPL-2.0
# closure.c and special.c are generated from the NixOS closure by the
# `nixamura` tool (tools/); the copies here are what the shared tree builds.
obj-$(CONFIG_NIXAMURA) += closure.o strict.o special.o report.o seal.o fixed.o trace.o recipes.o measure.o

# Programs built to bitcode, linked into the image. programs.c and
# programs.mk are generated per closure; the shared tree has none.
obj-$(CONFIG_NIXAMURA_BUILTIN) += direct.o builtin.o pdata.o programs.o
-include $(src)/programs.mk
