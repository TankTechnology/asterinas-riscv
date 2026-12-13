// SPDX-License-Identifier: MPL-2.0

use crate::{
    fs::file::file_table::FileTable,
    prelude::*,
    process::{CloneFlags, UserNamespace, posix_thread::ContextPthreadAdminApi},
};

/// Provides administrative APIs for disassociating execution contexts.
pub(crate) trait ContextUnshareAdminApi {
    /// Unshares the file table.
    fn unshare_files(&self);
    /// Unshares System V semaphore.
    fn unshare_sysvsem(&self);
    /// Creates and enters new namespaces as specified by the `flags` argument.
    fn unshare_fs_and_namespaces(&self, flags: CloneFlags) -> Result<()>;
}

impl ContextUnshareAdminApi for Context<'_> {
    fn unshare_files(&self) {
        let mut pthread_file_table = self.posix_thread.file_table().lock();
        let mut thread_local_file_table = self.thread_local.borrow_file_table_mut();

        let new_file_table = FileTable::fork_from(&thread_local_file_table.read());

        *pthread_file_table = Some(new_file_table.clone_ro());
        *thread_local_file_table = new_file_table;
    }

    fn unshare_sysvsem(&self) {
        self.posix_thread
            .sem_undo()
            .detach(self.process.saved_pid());
    }

    fn unshare_fs_and_namespaces(&self, flags: CloneFlags) -> Result<()> {
        let creating_user_ns = flags.contains(CloneFlags::CLONE_NEWUSER);
        let user_ns_ref = if creating_user_ns {
            UserNamespace::create_for(self)?
        } else {
            self.thread_local.borrow_user_ns().clone()
        };

        let mut pthread_ns_proxy = self.posix_thread.ns_proxy().lock();
        let mut thread_local_ns_proxy = self.thread_local.borrow_ns_proxy_mut();

        let new_ns_proxy = thread_local_ns_proxy.new_clone(
            &user_ns_ref,
            self.process.as_ref(),
            self.posix_thread,
            flags,
        )?;

        if flags.contains(CloneFlags::CLONE_FS) {
            let mut fs = self.thread_local.borrow_fs_mut();
            let new_fs = Arc::new(fs.as_ref().clone());
            if flags.contains(CloneFlags::CLONE_NEWNS) {
                new_fs
                    .resolver()
                    .write()
                    .switch_to_mnt_ns(new_ns_proxy.mnt_ns())?;
            }
            self.posix_thread.set_fs(new_fs.clone());
            *fs = new_fs;
        }

        // Publish only after all fallible namespace and filesystem work has succeeded.
        if creating_user_ns {
            let mut current = self.process.user_ns().lock();
            *current = user_ns_ref.clone();
            *self.thread_local.borrow_user_ns_mut() = user_ns_ref;
            self.credentials_mut().reset_user_namespace_caps();
        }
        *pthread_ns_proxy = Some(new_ns_proxy.clone());
        *thread_local_ns_proxy = new_ns_proxy;

        Ok(())
    }
}
