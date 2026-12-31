// SPDX-License-Identifier: MPL-2.0

//! The init stack for the process.
//!
//! The init stack is used to store `argv`, `envp`, and auxiliary vectors.
//! We can read `argv` and `envp` of a process from the init stack.
//! Usually, the lowest address of the init stack is
//! the highest address of the user stack of the main thread.
//!
//! However, the init stack will be mapped to user space
//! and the user process can write the content of the init stack,
//! so the content reading from the init stack may not be the same as the initial one.
//!

use core::{
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
};

use self::aux_vec::{AuxKey, AuxVec};
use crate::{
    prelude::*,
    util::random::getrandom,
    vm::{
        page_cache::{VmoHandle, VmoOptions},
        perms::VmPerms,
        vmar::{VMAR_CAP_ADDR, Vmar, VmarMapOffset},
    },
};

pub(crate) mod aux_vec;

/// Set the initial stack size to 8 megabytes, following the default Linux stack size limit.
pub(crate) const INIT_STACK_SIZE: usize = 8 * 1024 * 1024; // 8 MB

/// The maximum number of argument or environment strings that can be supplied to
/// the `execve` system call.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.15/source/include/uapi/linux/binfmts.h#L15>.
pub(crate) const MAX_NR_STRING_ARGS: usize = i32::MAX as usize;

/// The maximum size, in bytes, of a single argument or environment string
/// (`argv` / `envp`) accepted by `execve`.
///
/// Reference: <https://elixir.bootlin.com/linux/v6.15/source/include/uapi/linux/binfmts.h#L16>.
pub(crate) const MAX_LEN_STRING_ARG: usize = PAGE_SIZE * 32;

/*
 * Illustration of the virtual memory space containing the processes' init stack:
 *
 *  (high address)
 *  +---------------------+ <------+ Highest address
 *  |                     |          Random stack paddings
 *  +---------------------+ <------+ The base of stack (stack grows down)
 *  |                     |
 *  | Null-terminated     |
 *  | strings referenced  |
 *  | by variables below  |
 *  |                     |
 *  +---------------------+
 *  | AT_NULL             |
 *  +---------------------+
 *  | AT_NULL             |
 *  +---------------------+
 *  | ...                 |
 *  +---------------------+
 *  | aux_val[0]          |
 *  +---------------------+
 *  | aux_key[0]          | <------+ Auxiliary table
 *  +---------------------+
 *  | NULL                |
 *  +---------------------+
 *  | ...                 |
 *  +---------------------+
 *  | char* envp[0]       | <------+ Environment variables
 *  +---------------------+
 *  | NULL                |
 *  +---------------------+
 *  | char* argv[argc-1]  |
 *  +---------------------+
 *  | ...                 |
 *  +---------------------+
 *  | char* argv[0]       |
 *  +---------------------+
 *  | long argc           | <------+ Program arguments
 *  +---------------------+
 *  |                     |
 *  |                     |
 *  +---------------------+
 *  |                     |
 *  +---------------------+ <------+ User stack default rlimit
 *  (low address)
 */

/// The initial portion of the main stack of a process.
pub(crate) struct InitStack {
    /// The top address of the init stack.
    ///
    /// The stack grows down from this address.
    initial_top: Vaddr,
    /// The maximum size of the stack.
    max_size: usize,
    /// The current stack pointer.
    ///
    /// Before initialization, `pos` points to `initial_top`.
    /// After initialization, `pos` points to the top of the process stack.
    pos: AtomicUsize,
    auxv_range: SpinLock<Range<Vaddr>>,
    argv_range: SpinLock<Range<Vaddr>>,
    envp_range: SpinLock<Range<Vaddr>>,
}

impl Clone for InitStack {
    fn clone(&self) -> Self {
        Self {
            initial_top: self.initial_top,
            max_size: self.max_size,
            pos: AtomicUsize::new(self.pos.load(Ordering::Relaxed)),
            auxv_range: SpinLock::new(self.auxv_range.lock().clone()),
            argv_range: SpinLock::new(self.argv_range.lock().clone()),
            envp_range: SpinLock::new(self.envp_range.lock().clone()),
        }
    }
}

impl InitStack {
    pub(crate) fn new() -> Self {
        let nr_pages_padding = {
            // We do not want the stack top too close to `VMAR_CAP_ADDR`.
            // So we add this fixed padding. Any small value greater than zero will do.
            const NR_FIXED_PADDING_PAGES: usize = 7;

            // Some random padding pages are added as a simple measure to
            // make the stack values of a buggy user program harder
            // to be exploited by attackers.
            let mut nr_random_padding_pages: u8 = 0;
            getrandom(nr_random_padding_pages.as_mut_bytes());

            nr_random_padding_pages as usize + NR_FIXED_PADDING_PAGES
        };
        let initial_top = VMAR_CAP_ADDR - PAGE_SIZE * nr_pages_padding;
        let max_size = INIT_STACK_SIZE;

        Self {
            initial_top,
            max_size,
            pos: AtomicUsize::new(initial_top),
            auxv_range: SpinLock::new(0..0),
            argv_range: SpinLock::new(0..0),
            envp_range: SpinLock::new(0..0),
        }
    }

    /// Returns the top address of the user stack.
    ///
    /// This method should only be called after the stack is initialized.
    pub(crate) fn user_stack_top(&self) -> Vaddr {
        debug_assert!(self.is_initialized());

        self.pos()
    }

    /// Returns the range that held the initial arguments.
    pub(crate) fn argv_range(&self) -> Range<Vaddr> {
        self.argv_range.lock().clone()
    }

    /// Returns the range that held the initial environment variables.
    pub(crate) fn envp_range(&self) -> Range<Vaddr> {
        self.envp_range.lock().clone()
    }

    /// Maps the VMO of the init stack and constructs a writer to initialize its content.
    pub(super) fn map_and_write(
        &self,
        vmar: &Vmar,
        argv: Vec<CString>,
        envp: Vec<CString>,
        auxvec: AuxVec,
    ) -> Result<()> {
        self.set_uninitialized();

        let vmo = {
            let vmo_options = VmoOptions::new(self.max_size);
            vmo_options.alloc()?
        };
        let vmar_map_options = {
            let perms = VmPerms::READ | VmPerms::WRITE;
            let map_addr = self.initial_top - self.max_size;
            debug_assert!(map_addr.is_multiple_of(PAGE_SIZE));
            vmar.new_map(self.max_size, perms)
                .offset(VmarMapOffset::FixedNoReplace(map_addr))
                .vmo(vmo.clone_handle())
        };
        vmar_map_options.build()?;

        let writer = InitStackWriter {
            pos: &self.pos,
            vmo,
            argv,
            envp,
            auxvec,
            map_addr: self.initial_top - self.max_size,
            initial_top: self.initial_top,
        };
        let (auxv_range, argv_range, envp_range) = writer.write()?;

        *self.auxv_range.lock() = auxv_range;
        *self.argv_range.lock() = argv_range;
        *self.envp_range.lock() = envp_range;

        Ok(())
    }

    /// Constructs a reader to parse the content of an `InitStack`.
    ///
    /// This method should only be called after the stack is initialized.
    pub(super) fn reader<'a>(&self, vmar: &'a Vmar) -> InitStackReader<'a> {
        debug_assert!(self.is_initialized());

        InitStackReader {
            vmar,
            auxv_range: self.auxv_range.lock().clone(),
            argv_range: self.argv_range.lock().clone(),
            envp_range: self.envp_range.lock().clone(),
        }
    }

    fn is_initialized(&self) -> bool {
        self.pos() != self.initial_top
    }

    fn set_uninitialized(&self) {
        self.pos.store(self.initial_top, Ordering::Relaxed);
    }

    fn pos(&self) -> Vaddr {
        self.pos.load(Ordering::Relaxed)
    }
}

/// A writer to initialize the content of an `InitStack`.
struct InitStackWriter<'a> {
    pos: &'a AtomicUsize,
    vmo: VmoHandle,
    argv: Vec<CString>,
    envp: Vec<CString>,
    auxvec: AuxVec,
    /// The mapping address of the `InitStack`.
    map_addr: usize,
    /// The top virtual address of the `InitStack`.
    initial_top: usize,
}

impl InitStackWriter<'_> {
    /// Writes the content to the init stack in a single batched VMO write.
    ///
    /// Returns the range of auxv, argv and envp in the init stack.
    fn write(mut self) -> Result<(Range<Vaddr>, Range<Vaddr>, Range<Vaddr>)> {
        // Compute an upper bound on total bytes needed so all downward writes
        // land in one contiguous buffer and commit with a single `Vmo::write`.
        let envp_bytes: usize = self.envp.iter().map(|s| s.as_bytes_with_nul().len()).sum();
        let argv_bytes: usize = self.argv.iter().map(|s| s.as_bytes_with_nul().len()).sum();
        // +1 for AT_RANDOM (added below), +1 for AT_NULL
        let auxvec_max_bytes = (self.auxvec.table().len() + 2) * (size_of::<u64>() * 2);
        let pointers_bytes =
            (self.envp.len() + 1 + self.argv.len() + 1 + 1) * size_of::<u64>();
        // 16B random + up to 24B alignment/padding slack
        let max_size = envp_bytes
            .checked_add(argv_bytes)
            .and_then(|n| n.checked_add(auxvec_max_bytes))
            .and_then(|n| n.checked_add(pointers_bytes))
            .and_then(|n| n.checked_add(48))
            .ok_or_else(|| errno!(E2BIG, "the init stack overflows"))?;
        if max_size > self.initial_top - self.map_addr {
            return Err(errno!(E2BIG, "the init stack overflows"));
        }

        let buf_base = self.initial_top - max_size;
        let mut buf = vec![0u8; max_size];
        let mut cur_pos = self.initial_top;

        let write_bytes = |pos: &mut usize, buf: &mut [u8], bytes: &[u8]| -> Result<u64> {
            let new_pos = pos
                .checked_sub(bytes.len())
                .filter(|&p| p >= buf_base)
                .ok_or_else(|| errno!(E2BIG, "the init stack overflows"))?;
            *pos = new_pos;
            buf[new_pos - buf_base..new_pos - buf_base + bytes.len()].copy_from_slice(bytes);
            Ok(new_pos as u64)
        };
        let write_u64 = |pos: &mut usize, buf: &mut [u8], val: u64| -> Result<u64> {
            let new_pos = pos
                .checked_sub(size_of::<u64>())
                .map(|p| p & !(align_of::<u64>() - 1))
                .filter(|&p| p >= buf_base)
                .ok_or_else(|| errno!(E2BIG, "the init stack overflows"))?;
            *pos = new_pos;
            buf[new_pos - buf_base..new_pos - buf_base + size_of::<u64>()]
                .copy_from_slice(&val.to_ne_bytes());
            Ok(new_pos as u64)
        };

        // Write envp strings.
        let envp_end = cur_pos;
        let mut envp_pointers = Vec::with_capacity(self.envp.len());
        for envp in self.envp.iter() {
            let pointer = write_bytes(&mut cur_pos, &mut buf, envp.as_bytes_with_nul())?;
            envp_pointers.push(pointer);
        }
        let envp_start = cur_pos;

        // Write argv strings.
        let argv_end = cur_pos;
        let mut argv_pointers = Vec::with_capacity(self.argv.len());
        for argv in self.argv.iter().rev() {
            let pointer = write_bytes(&mut cur_pos, &mut buf, argv.as_bytes_with_nul())?;
            debug!("argv address = 0x{:x}", pointer);
            argv_pointers.push(pointer);
        }
        argv_pointers.reverse();
        let argv_start = cur_pos;

        // Generate random values for the auxiliary vector.
        let random_value = generate_random_for_aux_vec();
        let random_value_pointer = write_bytes(&mut cur_pos, &mut buf, &random_value)?;
        self.auxvec.set(AuxKey::AT_RANDOM, random_value_pointer);

        // Ensure 8-byte alignment, then 16-byte alignment for final user stack top.
        write_u64(&mut cur_pos, &mut buf, 0)?;
        let auxvec_size = (self.auxvec.table().len() + 1) * (size_of::<u64>() * 2);
        let envp_pointers_size = (envp_pointers.len() + 1) * size_of::<u64>();
        let argv_pointers_size = (argv_pointers.len() + 1) * size_of::<u64>();
        let argc_size = size_of::<u64>();
        let to_write_size = auxvec_size + envp_pointers_size + argv_pointers_size + argc_size;
        if !(cur_pos - to_write_size).is_multiple_of(16) {
            write_u64(&mut cur_pos, &mut buf, 0)?;
        }

        // Write auxiliary vector.
        let auxv_end = cur_pos;
        write_u64(&mut cur_pos, &mut buf, 0)?;
        write_u64(&mut cur_pos, &mut buf, AuxKey::AT_NULL as u64)?;
        for (&aux_key, &aux_value) in self.auxvec.table().iter() {
            write_u64(&mut cur_pos, &mut buf, aux_value)?;
            write_u64(&mut cur_pos, &mut buf, aux_key as u64)?;
        }
        let auxv_start = cur_pos;

        // Write envp pointers.
        write_u64(&mut cur_pos, &mut buf, 0)?;
        for &envp_pointer in envp_pointers.iter().rev() {
            write_u64(&mut cur_pos, &mut buf, envp_pointer)?;
        }

        // Write argv pointers.
        write_u64(&mut cur_pos, &mut buf, 0)?;
        for &argv_pointer in argv_pointers.iter().rev() {
            write_u64(&mut cur_pos, &mut buf, argv_pointer)?;
        }

        // Write argc.
        write_u64(&mut cur_pos, &mut buf, self.argv.len() as u64)?;

        // Ensure the stack top is 16-byte aligned.
        debug_assert_eq!(cur_pos & !0xf, cur_pos);

        // Single batched write to the stack VMO.
        let slice = &buf[cur_pos - buf_base..];
        let mut reader = VmReader::from(slice).to_fallible();
        self.vmo.write(cur_pos - self.map_addr, &mut reader)?;
        self.pos.store(cur_pos, Ordering::Relaxed);

        Ok((
            auxv_start..auxv_end,
            argv_start..argv_end,
            envp_start..envp_end,
        ))
    }
}

fn generate_random_for_aux_vec() -> [u8; 16] {
    let mut rand_val = [0; 16];
    getrandom(&mut rand_val);
    rand_val
}

/// A reader to parse the content of an `InitStack`.
pub(crate) struct InitStackReader<'a> {
    vmar: &'a Vmar,
    auxv_range: Range<Vaddr>,
    argv_range: Range<Vaddr>,
    envp_range: Range<Vaddr>,
}

impl InitStackReader<'_> {
    /// Reads auxv at the `offset` from the process init stack.
    pub(crate) fn auxv(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        self.read_range(offset, writer, &self.auxv_range)
    }

    /// Reads argv at the `offset` from the process init stack.
    pub(crate) fn argv(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        self.read_range(offset, writer, &self.argv_range)
    }

    /// Reads envp at the `offset` from the process init stack.
    pub(crate) fn envp(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        self.read_range(offset, writer, &self.envp_range)
    }

    fn read_range(
        &self,
        offset: usize,
        writer: &mut VmWriter,
        range: &Range<Vaddr>,
    ) -> Result<usize> {
        if offset >= range.end - range.start {
            return Ok(0);
        }

        let read_at = range.start + offset;
        writer.limit(range.end - read_at);
        let bytes_read = self.vmar.read_alien(read_at, writer)?;

        Ok(bytes_read)
    }
}
