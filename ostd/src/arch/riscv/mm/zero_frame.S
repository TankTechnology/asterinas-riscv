/* SPDX-License-Identifier: MPL-2.0 */

.text
.balign 4
.global __riscv_zero_frame
.type __riscv_zero_frame, @function
__riscv_zero_frame: # (dst: *mut u8)
    li t0, {page_size}
    add t0, a0, t0
.Lzero_frame_loop:
    sd zero, 0(a0)
    sd zero, 8(a0)
    sd zero, 16(a0)
    sd zero, 24(a0)
    sd zero, 32(a0)
    sd zero, 40(a0)
    sd zero, 48(a0)
    sd zero, 56(a0)
    addi a0, a0, 64
    bne a0, t0, .Lzero_frame_loop
    ret
.size __riscv_zero_frame, .-__riscv_zero_frame
