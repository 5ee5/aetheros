#ifndef KERNEL_FS_VFS_H
#define KERNEL_FS_VFS_H

#include <stdbool.h>
#include <stdint.h>

#include "fs/ext2.h"

/* Mount the root filesystem (backed by the first AHCI disk + GPT partition 0 + ext2). */
bool vfs_init(void);

/* Open a file read-only by absolute path.  Returns a kernel fd cookie (≥0) or
   <0 on error. */
int vfs_open(const char *path);

/* Read up to `size` bytes from an open fd into `buf`. Returns bytes read or <0;
   -9 (EBADF) if the descriptor was opened write-only. */
int64_t vfs_read(int fd, void *buf, uint32_t size);

/* Close a kernel fd. */
void vfs_close(int fd);

/* Return the file size for `path`, or UINT64_MAX on error. */
uint64_t vfs_file_size(const char *path);

/* List entries in directory `path` into `buf` as "name\n" lines.
   flags bit 0: include "." and "..".
   Returns bytes written (not including NUL), 0 on error. */
uint32_t vfs_listdir(const char *path, char *buf, uint32_t bufsz, uint32_t flags);

/* Write up to `size` bytes from `buf` to open fd.  Returns bytes written or <0;
   -9 (EBADF) if the descriptor was not opened for writing. */
int64_t vfs_write(int fd, const void *buf, uint32_t size);

/* Open (or create if O_CREAT) a file.  flags are the open(2) bits: access mode
   in the low two (0=read, 1=write, 2=both), 0x40=O_CREAT, 0x200=O_TRUNC,
   0x400=O_APPEND.  The access mode is remembered and enforced by vfs_read and
   vfs_write.  Returns a kernel fd cookie (>=0) or a negative errno: -2 ENOENT,
   -13 EACCES, -21 EISDIR (directories cannot be opened), -22 EINVAL, -23 ENFILE. */
int vfs_open_ex(const char *path, int flags);

/* Create a regular file at `path`.  Returns 0 on success or -1 on error. */
int vfs_creat(const char *path);

/* Create a directory at `path`.  Returns 0 on success or -1 on error. */
int vfs_mkdir(const char *path);

/* Remove the file at `path`.  Returns 0 on success or -1 on error. */
int vfs_unlink(const char *path);

/* Remove an empty directory.  0 on success, -1 on failure (missing, not a
   directory, not empty, or no write permission on the parent). */
int vfs_rmdir(const char *path);

/* Change working directory for the current process. */
int vfs_chdir(const char *path);

/* Get working directory for the current process into `buf`. */
int vfs_getcwd(char *buf, uint32_t size);

/* Stat an open descriptor's inode: mode/uid/gid and, optionally, size.  Use
   this instead of a second path lookup when a decision must apply to the exact
   file already opened (see the setuid path in spawn_process). */
int vfs_fstat(int fd, uint16_t *out_mode, uint32_t *out_uid, uint32_t *out_gid,
              uint64_t *out_size);

/* Return the mode, owner uid, and owner gid of a file. Returns 0 on success, -1 on error. */
int vfs_file_stat(const char *path, uint16_t *out_mode, uint32_t *out_uid, uint32_t *out_gid);

/* Set the owner uid/gid of a file. Returns 0 on success, -1 on error. */
int vfs_chown(const char *path, uint32_t uid, uint32_t gid);

/* Change permission bits of a file. Returns 0 on success, -1 on error. */
int vfs_chmod(const char *path, uint16_t mode);

/* Fill `out` with full file metadata. Returns 0 on success, -1 on error. */
int vfs_stat(const char *path, ext2_stat_t *out);

/* Rename or move `old_path` to `new_path`. Returns 0 on success, -1 on error. */
int vfs_rename(const char *old_path, const char *new_path);

/* Return total and free bytes on the root filesystem. */
void vfs_disk_stats(uint64_t *total_bytes, uint64_t *free_bytes);

#endif
