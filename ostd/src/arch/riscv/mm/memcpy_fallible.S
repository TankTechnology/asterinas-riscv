/* SPDX-License-Identifier: MPL-2.0 */

.text

# Copies `size` bytes from `src` to `dst`. This function works with exception
# handling and can recover from a page fault. The source range must not overlap
# with the destination range (In virtual address level. Their corresponding
# physical addresses can be overlapped).
#
# Returns number of bytes that failed to copy.
#
# Use only naturally aligned word accesses. Align dst to 8 bytes first; when
# src is still unaligned modulo 8, merge two aligned loads with shifts and
# store aligned words. Copy four words per iteration on the aligned path.
# A fault in the unaligned loop resumes at the byte loop so any remaining valid
# bytes before the faulting page are still copied. Each load/store pair has its
# own fixup so a fault reports the exact number of uncopied bytes.
.global __memcpy_fallible
.type __memcpy_fallible, @function
__memcpy_fallible: # (dst: *mut u8, src: *const u8, size: usize) -> usize
    li t1, {SSTATUS_SUM}
    csrs sstatus, t1

memcpy_align:
    beqz a2, memcpy_exit
    andi t2, a0, 7
    beqz t2, memcpy_dst_aligned
memcpy_lb:
    lb t0, (a1)
memcpy_sb:
    sb t0, (a0)
    addi a0, a0, 1
    addi a1, a1, 1
    addi a2, a2, -1
    j memcpy_align

memcpy_dst_aligned:
    andi t4, a1, 7
    bnez t4, memcpy_unaligned_src
    j memcpy_blocks

# dst is 8-byte aligned and src has a nonzero offset s = t4 in 1..=7.
# Load two adjacent aligned words per iteration and funnel-shift them so that
# all stores to dst stay aligned and neither load reads outside [a1, a1 + a2):
# with a2 >= 16 and s >= 1, bytes t2..t2+15 lie strictly inside [a1, a1 + a2).
memcpy_unaligned_src:
    slli t4, t4, 3
    li t5, 64
    sub t5, t5, t4
    andi t2, a1, -8
    li t3, 16
memcpy_unaligned_loop:
    bltu a2, t3, memcpy_tail
memcpy_unalign_ld0:
    ld t0, 0(t2)
memcpy_unalign_ld8:
    ld t6, 8(t2)
    srl t0, t0, t4
    sll t6, t6, t5
    or t0, t0, t6
memcpy_unalign_sd:
    sd t0, 0(a0)
    addi a0, a0, 8
    addi a1, a1, 8
    addi t2, t2, 8
    addi a2, a2, -8
    j memcpy_unaligned_loop

memcpy_blocks:
    li t3, 64
    bltu a2, t3, memcpy_words
memcpy_block_ld0:
    ld t0, 0(a1)
memcpy_block_ld8:
    ld t2, 8(a1)
memcpy_block_ld16:
    ld t4, 16(a1)
memcpy_block_ld24:
    ld t5, 24(a1)
memcpy_block_ld32:
    ld t6, 32(a1)
memcpy_block_ld40:
    ld a3, 40(a1)
memcpy_block_ld48:
    ld a4, 48(a1)
memcpy_block_ld56:
    ld a5, 56(a1)
memcpy_block_sd0:
    sd t0, 0(a0)
memcpy_block_sd8:
    sd t2, 8(a0)
memcpy_block_sd16:
    sd t4, 16(a0)
memcpy_block_sd24:
    sd t5, 24(a0)
memcpy_block_sd32:
    sd t6, 32(a0)
memcpy_block_sd40:
    sd a3, 40(a0)
memcpy_block_sd48:
    sd a4, 48(a0)
memcpy_block_sd56:
    sd a5, 56(a0)
    addi a0, a0, 64
    addi a1, a1, 64
    addi a2, a2, -64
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

# Only the fault path subtracts the bytes stored before the faulting store.
memcpy_fixup_56:
    addi a2, a2, -8
memcpy_fixup_48:
    addi a2, a2, -8
memcpy_fixup_40:
    addi a2, a2, -8
memcpy_fixup_32:
    addi a2, a2, -8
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
    .quad memcpy_tail
    .quad memcpy_block_ld8
    .quad memcpy_tail
    .quad memcpy_block_ld16
    .quad memcpy_tail
    .quad memcpy_block_ld24
    .quad memcpy_tail
    .quad memcpy_block_ld32
    .quad memcpy_tail
    .quad memcpy_block_ld40
    .quad memcpy_tail
    .quad memcpy_block_ld48
    .quad memcpy_tail
    .quad memcpy_block_ld56
    .quad memcpy_tail
    .quad memcpy_block_sd0
    .quad memcpy_exit
    .quad memcpy_block_sd8
    .quad memcpy_fixup_8
    .quad memcpy_block_sd16
    .quad memcpy_fixup_16
    .quad memcpy_block_sd24
    .quad memcpy_fixup_24
    .quad memcpy_block_sd32
    .quad memcpy_fixup_32
    .quad memcpy_block_sd40
    .quad memcpy_fixup_40
    .quad memcpy_block_sd48
    .quad memcpy_fixup_48
    .quad memcpy_block_sd56
    .quad memcpy_fixup_56
    .quad memcpy_unalign_ld0
    .quad memcpy_tail
    .quad memcpy_unalign_ld8
    .quad memcpy_tail
    .quad memcpy_unalign_sd
    .quad memcpy_tail
.popsection
