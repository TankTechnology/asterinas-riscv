/* SPDX-License-Identifier: MPL-2.0 */

.text

# Copies `size` bytes from `src` to `dst`. This function works with exception
# handling and can recover from a page fault. The source range must not overlap
# with the destination range (In virtual address level. Their corresponding
# physical addresses can be overlapped).
#
# Returns number of bytes that failed to copy.
#
# Use only naturally aligned word accesses. With different offsets modulo
# eight, neither pointer can be advanced to align both, so copy bytes.
# Copy four words per iteration on the aligned path. Each load/store pair
# has its own fixup so a fault reports the exact number of uncopied bytes.
.global __memcpy_fallible
.type __memcpy_fallible, @function
__memcpy_fallible: # (dst: *mut u8, src: *const u8, size: usize) -> usize
    li t1, {SSTATUS_SUM}
    csrs sstatus, t1
    xor t2, a0, a1
    andi t2, t2, 7
    bnez t2, memcpy_tail

memcpy_align:
    beqz a2, memcpy_exit
    andi t2, a0, 7
    beqz t2, memcpy_blocks
memcpy_lb:
    lb t0, (a1)
memcpy_sb:
    sb t0, (a0)
    addi a0, a0, 1
    addi a1, a1, 1
    addi a2, a2, -1
    j memcpy_align

memcpy_blocks:
    li t3, 32
    bltu a2, t3, memcpy_words
memcpy_block_ld0:
    ld t0, 0(a1)
memcpy_block_sd0:
    sd t0, 0(a0)
memcpy_block_ld8:
    ld t0, 8(a1)
memcpy_block_sd8:
    sd t0, 8(a0)
memcpy_block_ld16:
    ld t0, 16(a1)
memcpy_block_sd16:
    sd t0, 16(a0)
memcpy_block_ld24:
    ld t0, 24(a1)
memcpy_block_sd24:
    sd t0, 24(a0)
    addi a0, a0, 32
    addi a1, a1, 32
    addi a2, a2, -32
    bgeu a2, t3, memcpy_block_ld0

memcpy_words:
    li t3, 8
    bltu a2, t3, memcpy_tail
memcpy_word_loop:
memcpy_ld:
    ld t0, (a1)
memcpy_sd:
    sd t0, (a0)
    addi a0, a0, 8
    addi a1, a1, 8
    addi a2, a2, -8
    bgeu a2, t3, memcpy_word_loop

memcpy_tail:
    beqz a2, memcpy_exit
memcpy_tail_loop:
memcpy_tail_load:
    lb t0, (a1)
memcpy_tail_store:
    sb t0, (a0)
    addi a0, a0, 1
    addi a1, a1, 1
    addi a2, a2, -1
    bnez a2, memcpy_tail_loop

memcpy_exit:
    mv a0, a2
    csrc sstatus, t1
    ret

# Only the fault path subtracts the bytes stored before the faulting pair.
memcpy_fixup_24:
    addi a2, a2, -8
memcpy_fixup_16:
    addi a2, a2, -8
memcpy_fixup_8:
    addi a2, a2, -8
    j memcpy_exit
.size __memcpy_fallible, .-__memcpy_fallible

.pushsection .ex_table, "a", @progbits
    .balign 8
    .quad memcpy_lb
    .quad memcpy_exit
    .quad memcpy_sb
    .quad memcpy_exit
    .quad memcpy_tail_load
    .quad memcpy_exit
    .quad memcpy_tail_store
    .quad memcpy_exit
    .quad memcpy_ld
    .quad memcpy_exit
    .quad memcpy_sd
    .quad memcpy_exit
    .quad memcpy_block_ld0
    .quad memcpy_exit
    .quad memcpy_block_sd0
    .quad memcpy_exit
    .quad memcpy_block_ld8
    .quad memcpy_fixup_8
    .quad memcpy_block_sd8
    .quad memcpy_fixup_8
    .quad memcpy_block_ld16
    .quad memcpy_fixup_16
    .quad memcpy_block_sd16
    .quad memcpy_fixup_16
    .quad memcpy_block_ld24
    .quad memcpy_fixup_24
    .quad memcpy_block_sd24
    .quad memcpy_fixup_24
.popsection
