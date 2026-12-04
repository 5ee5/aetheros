#include "fs/ext2.h"

#include <stddef.h>
#include <stdint.h>

#include "lib/string.h"
#include "mem/heap.h"
#include "mem/pmm.h"
#include "mem/vmm.h"

/* ---- on-disk structures -------------------------------------------------- */

#define EXT2_SUPER_MAGIC  0xef53U
#define EXT2_ROOT_INO     2U
#define EXT2_FT_REG_FILE  1U
#define EXT2_FT_DIR       2U

/* Size of the parent/name buffers every path_split caller declares.  path_split
   bounds both of its outputs against this, so the two must stay in step. */
#define PATH_SPLIT_MAX    256U

typedef struct {
    uint32_t s_inodes_count;
    uint32_t s_blocks_count;
    uint32_t s_r_blocks_count;
    uint32_t s_free_blocks_count;
    uint32_t s_free_inodes_count;
    uint32_t s_first_data_block;
    uint32_t s_log_block_size;    /* block_size = 1024 << s_log_block_size */
    uint32_t s_log_frag_size;
    uint32_t s_blocks_per_group;
    uint32_t s_frags_per_group;
    uint32_t s_inodes_per_group;
    uint32_t s_mtime;
    uint32_t s_wtime;
    uint16_t s_mnt_count;
    uint16_t s_max_mnt_count;
    uint16_t s_magic;
    uint16_t s_state;
    uint16_t s_errors;
    uint16_t s_minor_rev_level;
    uint32_t s_lastcheck;
    uint32_t s_checkinterval;
    uint32_t s_creator_os;
    uint32_t s_rev_level;
    uint16_t s_def_resuid;
    uint16_t s_def_resgid;
    /* EXT2_DYNAMIC_REV fields: */
    uint32_t s_first_ino;
    uint16_t s_inode_size;
    /* (rest ignored) */
    uint8_t  _pad[1024 - 88];
} __attribute__((packed)) ext2_super_t;

typedef struct {
    uint32_t bg_block_bitmap;
    uint32_t bg_inode_bitmap;
    uint32_t bg_inode_table;
    uint16_t bg_free_blocks_count;
    uint16_t bg_free_inodes_count;
    uint16_t bg_used_dirs_count;
    uint16_t bg_pad;
    uint8_t  bg_reserved[12];
} __attribute__((packed)) ext2_bgd_t;

typedef struct {
    uint16_t i_mode;
    uint16_t i_uid;
    uint32_t i_size;
    uint32_t i_atime;
    uint32_t i_ctime;
    uint32_t i_mtime;
    uint32_t i_dtime;
    uint16_t i_gid;
    uint16_t i_links_count;
    uint32_t i_blocks;   /* 512-byte blocks */
    uint32_t i_flags;
    uint32_t i_osd1;
    uint32_t i_block[15]; /* 12 direct + 1 indirect + 1 dbl + 1 triple */
    uint32_t i_generation;
    uint32_t i_file_acl;
    uint32_t i_dir_acl; /* high 32 bits of size for regular files rev>=1 */
    uint32_t i_faddr;
    uint8_t  i_osd2[12];
} __attribute__((packed)) ext2_inode_t;

typedef struct {
    uint32_t inode;
    uint16_t rec_len;
    uint8_t  name_len;
    uint8_t  file_type;
    char     name[];
} __attribute__((packed)) ext2_dirent_t;

/* ---- filesystem handle ---------------------------------------------------- */

struct ext2_fs {
    blkdev_t    *dev;
    uint64_t     part_lba;          /* partition start in device sectors */
    uint32_t     block_size;        /* bytes */
    uint32_t     inodes_per_group;
    uint32_t     blocks_per_group;
    uint32_t     inode_size;
    uint32_t     first_data_block;
    uint64_t     bgd_block;         /* first block of BGD table */
    uint8_t     *scratch;           /* one block of heap memory */
    ext2_super_t cached_sb;         /* superblock cached for write-back */
};

/* ---- I/O helpers ---------------------------------------------------------- */

static uint64_t dmap_base;

static void *pv(uint64_t phys) {
    return (void *)(uintptr_t)(dmap_base + phys);
}

/* Read `block_no` of the filesystem into `out_buf` (must be block_size bytes). */
static bool read_block(ext2_fs_t *fs, uint32_t block_no, void *out_buf)
{
    uint32_t secs_per_block = fs->block_size / 512;
    uint64_t lba = fs->part_lba + (uint64_t)block_no * secs_per_block;

    /* We need a PMM page for AHCI DMA. */
    uint64_t p = pmm_alloc_page();
    if (p == PMM_ALLOC_FAILED) return false;
    void *vp = pv(p);

    bool ok = false;
    for (uint32_t s = 0; s < secs_per_block; s += 8) {
        uint32_t batch = secs_per_block - s;
        if (batch > 8) batch = 8;
        if (!blkdev_read(fs->dev, lba + s, batch, (uint8_t *)vp + s * 512)) goto out;
    }
    memcpy(out_buf, vp, fs->block_size);
    ok = true;
out:
    pmm_free_page(p);
    return ok;
}

/* Read the inode for inode number `ino` into `out`. */
static bool read_inode(ext2_fs_t *fs, uint32_t ino, ext2_inode_t *out)
{
    if (ino == 0) return false;
    uint32_t group  = (ino - 1) / fs->inodes_per_group;
    uint32_t index  = (ino - 1) % fs->inodes_per_group;

    /* Read the block group descriptor for this group. */
    uint32_t bgd_block = (uint32_t)fs->bgd_block;
    uint32_t bgds_per_block = fs->block_size / sizeof(ext2_bgd_t);
    uint32_t bgd_blk_offset = group / bgds_per_block;
    uint32_t bgd_entry_slot = group % bgds_per_block;

    uint8_t *tmp = fs->scratch;
    if (!read_block(fs, bgd_block + bgd_blk_offset, tmp)) return false;
    ext2_bgd_t bgd;
    memcpy(&bgd, tmp + bgd_entry_slot * sizeof(ext2_bgd_t), sizeof(bgd));

    /* Compute which block of the inode table contains this inode. */
    uint32_t inodes_per_block = fs->block_size / fs->inode_size;
    uint32_t inode_block = bgd.bg_inode_table + index / inodes_per_block;
    uint32_t inode_slot  = index % inodes_per_block;

    if (!read_block(fs, inode_block, tmp)) return false;
    memcpy(out, tmp + inode_slot * fs->inode_size, sizeof(ext2_inode_t));
    return true;
}

/* Defined below, next to the block-freeing walkers it mirrors. */
static uint32_t count_inode_blocks(ext2_fs_t *fs, const ext2_inode_t *inode);

/* ---- Write helpers -------------------------------------------------------- */

#define EXT2_IMODE_REG  0x8000U
#define EXT2_IMODE_DIR  0x4000U

/* Write `block_no` from `in_buf` (block_size bytes) to disk. */
static bool write_block(ext2_fs_t *fs, uint32_t block_no, const void *in_buf)
{
    uint32_t secs_per_block = fs->block_size / 512;
    uint64_t lba = fs->part_lba + (uint64_t)block_no * secs_per_block;

    uint64_t phys = pmm_alloc_page();
    if (phys == PMM_ALLOC_FAILED) return false;
    void *vp = pv(phys);
    memcpy(vp, in_buf, fs->block_size);

    bool ok = true;
    for (uint32_t s = 0; s < secs_per_block; s += 8) {
        uint32_t batch = secs_per_block - s;
        if (batch > 8) batch = 8;
        if (!blkdev_write(fs->dev, lba + s, batch, (uint8_t *)vp + s * 512)) {
            ok = false;
            break;
        }
    }
    pmm_free_page(phys);
    return ok;
}

/* Write the cached superblock back to disk. */
static bool write_super(ext2_fs_t *fs)
{
    /* Superblock lives at byte offset 1024 in the partition = part_lba + 2 sectors. */
    uint64_t phys = pmm_alloc_page();
    if (phys == PMM_ALLOC_FAILED) return false;
    void *vp = pv(phys);
    memset(vp, 0, 4096);
    memcpy(vp, &fs->cached_sb, sizeof(ext2_super_t));
    bool ok = blkdev_write(fs->dev, fs->part_lba + 2, 2, vp);
    pmm_free_page(phys);
    return ok;
}

/* Write inode `ino` from `in` back to the inode table. */
static bool write_inode(ext2_fs_t *fs, uint32_t ino, const ext2_inode_t *in)
{
    if (ino == 0) return false;
    uint32_t group = (ino - 1) / fs->inodes_per_group;
    uint32_t index = (ino - 1) % fs->inodes_per_group;

    uint32_t bgds_per_block  = fs->block_size / sizeof(ext2_bgd_t);
    uint32_t bgd_blk_offset  = group / bgds_per_block;
    uint32_t bgd_entry_slot  = group % bgds_per_block;

    uint8_t *tmp = kmalloc(fs->block_size);
    if (!tmp) return false;

    if (!read_block(fs, (uint32_t)fs->bgd_block + bgd_blk_offset, tmp)) {
        kfree(tmp); return false;
    }
    ext2_bgd_t bgd;
    memcpy(&bgd, tmp + bgd_entry_slot * sizeof(ext2_bgd_t), sizeof(bgd));

    uint32_t inodes_per_block = fs->block_size / fs->inode_size;
    uint32_t inode_block      = bgd.bg_inode_table + index / inodes_per_block;
    uint32_t inode_slot       = index % inodes_per_block;

    if (!read_block(fs, inode_block, tmp)) { kfree(tmp); return false; }
    memcpy(tmp + inode_slot * fs->inode_size, in, sizeof(ext2_inode_t));
    bool ok = write_block(fs, inode_block, tmp);
    kfree(tmp);
    return ok;
}

/* Read BGD for group `g` into `bgd_out`. */
static bool read_bgd(ext2_fs_t *fs, uint32_t g, ext2_bgd_t *bgd_out,
                     uint32_t *blk_out, uint32_t *slot_out)
{
    uint32_t bgds_per_block = fs->block_size / sizeof(ext2_bgd_t);
    uint32_t blk  = (uint32_t)fs->bgd_block + g / bgds_per_block;
    uint32_t slot = g % bgds_per_block;
    if (blk_out)  *blk_out  = blk;
    if (slot_out) *slot_out = slot;
    if (!read_block(fs, blk, fs->scratch)) return false;
    memcpy(bgd_out, fs->scratch + slot * sizeof(ext2_bgd_t), sizeof(ext2_bgd_t));
    return true;
}

/* Write BGD for group `g` from `bgd`. */
static bool write_bgd(ext2_fs_t *fs, uint32_t g, const ext2_bgd_t *bgd)
{
    uint32_t bgds_per_block = fs->block_size / sizeof(ext2_bgd_t);
    uint32_t blk  = (uint32_t)fs->bgd_block + g / bgds_per_block;
    uint32_t slot = g % bgds_per_block;

    uint8_t *tmp = kmalloc(fs->block_size);
    if (!tmp) return false;
    if (!read_block(fs, blk, tmp)) { kfree(tmp); return false; }
    memcpy(tmp + slot * sizeof(ext2_bgd_t), bgd, sizeof(ext2_bgd_t));
    bool ok = write_block(fs, blk, tmp);
    kfree(tmp);
    return ok;
}

/* Keep the group's directory count in step with mkdir and rmdir.  It was never
   touched, so every directory created here left the descriptor disagreeing
   with the inode table (e2fsck: "Directories count wrong for group").  The
   count is advisory -- allocators use it to spread directories out -- but a
   filesystem this kernel has written to should still check clean. */
static void bgd_adjust_dirs(ext2_fs_t *fs, uint32_t ino, int delta)
{
    uint32_t g = (ino - 1) / fs->inodes_per_group;
    ext2_bgd_t bgd;
    if (!read_bgd(fs, g, &bgd, NULL, NULL)) return;
    if (delta < 0 && bgd.bg_used_dirs_count == 0) return;
    bgd.bg_used_dirs_count = (uint16_t)(bgd.bg_used_dirs_count + delta);
    write_bgd(fs, g, &bgd);
}

/* Allocate a data block.  Returns block number or 0 on failure. */
static uint32_t alloc_block(ext2_fs_t *fs)
{
    uint32_t num_groups = (fs->cached_sb.s_blocks_count +
                           fs->blocks_per_group - 1) / fs->blocks_per_group;

    for (uint32_t g = 0; g < num_groups; g++) {
        ext2_bgd_t bgd;
        if (!read_bgd(fs, g, &bgd, NULL, NULL)) continue;
        if (bgd.bg_free_blocks_count == 0) continue;

        uint8_t *bmap = kmalloc(fs->block_size);
        if (!bmap) return 0;
        if (!read_block(fs, bgd.bg_block_bitmap, bmap)) { kfree(bmap); continue; }

        uint32_t blocks_in_group = fs->blocks_per_group;
        if ((g + 1) * fs->blocks_per_group > fs->cached_sb.s_blocks_count)
            blocks_in_group = fs->cached_sb.s_blocks_count - g * fs->blocks_per_group;

        uint32_t bit = UINT32_MAX;
        for (uint32_t i = 0; i < blocks_in_group; i++) {
            if (!(bmap[i / 8] & (1U << (i % 8)))) { bit = i; break; }
        }
        if (bit == UINT32_MAX) { kfree(bmap); continue; }

        bmap[bit / 8] |= (1U << (bit % 8));
        write_block(fs, bgd.bg_block_bitmap, bmap);
        kfree(bmap);

        bgd.bg_free_blocks_count--;
        write_bgd(fs, g, &bgd);

        fs->cached_sb.s_free_blocks_count--;
        write_super(fs);

        uint32_t block_no = g * fs->blocks_per_group + fs->first_data_block + bit;
        /* Zero the new block. */
        uint8_t *zbuf = kmalloc(fs->block_size);
        if (zbuf) { memset(zbuf, 0, fs->block_size); write_block(fs, block_no, zbuf); kfree(zbuf); }
        return block_no;
    }
    return 0;
}

/* Free a data block. */
static void free_block(ext2_fs_t *fs, uint32_t block_no)
{
    if (block_no < fs->first_data_block) return;
    uint32_t idx = block_no - fs->first_data_block;
    uint32_t g   = idx / fs->blocks_per_group;
    uint32_t bit = idx % fs->blocks_per_group;

    ext2_bgd_t bgd;
    if (!read_bgd(fs, g, &bgd, NULL, NULL)) return;

    uint8_t *bmap = kmalloc(fs->block_size);
    if (!bmap) return;
    if (!read_block(fs, bgd.bg_block_bitmap, bmap)) { kfree(bmap); return; }

    bmap[bit / 8] &= ~(1U << (bit % 8));
    write_block(fs, bgd.bg_block_bitmap, bmap);
    kfree(bmap);

    bgd.bg_free_blocks_count++;
    write_bgd(fs, g, &bgd);

    fs->cached_sb.s_free_blocks_count++;
    write_super(fs);
}

/* Allocate an inode.  Returns inode number (1-based) or 0 on failure. */
static uint32_t alloc_inode(ext2_fs_t *fs)
{
    uint32_t num_groups = (fs->cached_sb.s_inodes_count +
                           fs->inodes_per_group - 1) / fs->inodes_per_group;

    for (uint32_t g = 0; g < num_groups; g++) {
        ext2_bgd_t bgd;
        if (!read_bgd(fs, g, &bgd, NULL, NULL)) continue;
        if (bgd.bg_free_inodes_count == 0) continue;

        uint8_t *bmap = kmalloc(fs->block_size);
        if (!bmap) return 0;
        if (!read_block(fs, bgd.bg_inode_bitmap, bmap)) { kfree(bmap); continue; }

        uint32_t bit = UINT32_MAX;
        for (uint32_t i = 0; i < fs->inodes_per_group; i++) {
            if (!(bmap[i / 8] & (1U << (i % 8)))) { bit = i; break; }
        }
        if (bit == UINT32_MAX) { kfree(bmap); continue; }

        bmap[bit / 8] |= (1U << (bit % 8));
        write_block(fs, bgd.bg_inode_bitmap, bmap);
        kfree(bmap);

        bgd.bg_free_inodes_count--;
        write_bgd(fs, g, &bgd);

        fs->cached_sb.s_free_inodes_count--;
        write_super(fs);

        return g * fs->inodes_per_group + bit + 1;
    }
    return 0;
}

/* Free inode `ino`. */
static void free_inode(ext2_fs_t *fs, uint32_t ino)
{
    if (ino < 2) return;
    uint32_t g   = (ino - 1) / fs->inodes_per_group;
    uint32_t bit = (ino - 1) % fs->inodes_per_group;

    ext2_bgd_t bgd;
    if (!read_bgd(fs, g, &bgd, NULL, NULL)) return;

    uint8_t *bmap = kmalloc(fs->block_size);
    if (!bmap) return;
    if (!read_block(fs, bgd.bg_inode_bitmap, bmap)) { kfree(bmap); return; }

    bmap[bit / 8] &= ~(1U << (bit % 8));
    write_block(fs, bgd.bg_inode_bitmap, bmap);
    kfree(bmap);

    bgd.bg_free_inodes_count++;
    write_bgd(fs, g, &bgd);

    fs->cached_sb.s_free_inodes_count++;
    write_super(fs);
}

/* Split an absolute path into parent dir path and leaf name.
   e.g. "/foo/bar" -> parent="/foo", name="bar"
        "/foo"     -> parent="/",    name="foo"

   Both output buffers are PATH_SPLIT_MAX bytes at every call site.  The leaf and
   the parent are BOTH length-checked against that: paths arrive here straight
   from userspace (sys_mkdir/creat/unlink/rename copy up to 512 bytes, and
   vfs_resolve normalizes into a 512-byte buffer), so a long parent prefix used to
   run off the end of a 256-byte kernel stack buffer -- and the kernel is built
   -fno-stack-protector.  Refusing the path is correct: nothing on a filesystem we
   created needs a component path this long. */
static bool path_split(const char *path, char *parent, char *name)
{
    const char *last = path;
    for (const char *p = path; *p; p++)
        if (*p == '/') last = p;

    uint32_t name_len = 0;
    const char *n = last + 1;
    while (n[name_len]) name_len++;
    if (name_len == 0 || name_len > PATH_SPLIT_MAX - 2) return false;

    uint32_t par_len = (uint32_t)(last - path);
    if (par_len > PATH_SPLIT_MAX - 1) return false;

    memcpy(name, n, name_len);
    name[name_len] = '\0';

    if (par_len == 0) { parent[0] = '/'; parent[1] = '\0'; }
    else { memcpy(parent, path, par_len); parent[par_len] = '\0'; }
    return true;
}

/* ---- Directory block layout ----------------------------------------------
   Directories may span more than the twelve direct blocks.  These three
   helpers are the only code that knows how a directory's blocks are laid out;
   every walker below iterates by index through them instead of reaching into
   i_block[] directly.  Reaching in directly is what capped a directory at 12
   blocks -- about 12 KiB, or roughly 300-500 entries.  Past that limit
   dir_add_entry freed the block it had just allocated and returned false, and
   lookup and listing could not see anything beyond the twelfth block, so files
   appeared to be created and then were simply invisible. */

static uint32_t dir_block_count(ext2_fs_t *fs, const ext2_inode_t *dir)
{
    uint32_t n = 0;
    for (int b = 0; b < 12; b++) {
        if (!dir->i_block[b]) return n;
        n++;
    }
    if (!dir->i_block[12]) return n;

    uint8_t *ind = kmalloc(fs->block_size);
    if (!ind) return n;
    if (read_block(fs, dir->i_block[12], ind)) {
        uint32_t ptrs = fs->block_size / 4;
        for (uint32_t i = 0; i < ptrs; i++) {
            if (!((uint32_t *)ind)[i]) break;
            n++;
        }
    }
    kfree(ind);
    return n;
}

/* Physical block behind the idx'th block of a directory, or 0 if absent. */
static uint32_t dir_block_at(ext2_fs_t *fs, const ext2_inode_t *dir, uint32_t idx)
{
    if (idx < 12) return dir->i_block[idx];

    uint32_t ptrs = fs->block_size / 4;
    uint32_t i = idx - 12U;
    if (i >= ptrs || !dir->i_block[12]) return 0;

    uint8_t *ind = kmalloc(fs->block_size);
    if (!ind) return 0;
    uint32_t bno = 0;
    if (read_block(fs, dir->i_block[12], ind)) bno = ((uint32_t *)ind)[i];
    kfree(ind);
    return bno;
}

/* Attach `bno` as the directory's next block, allocating the indirect block on
   the transition past the twelfth.  Does not write the inode; the caller does. */
static bool dir_block_append(ext2_fs_t *fs, ext2_inode_t *dir, uint32_t bno)
{
    for (int b = 0; b < 12; b++) {
        if (dir->i_block[b] == 0) {
            dir->i_block[b] = bno;
            return true;
        }
    }

    bool fresh = false;
    if (dir->i_block[12] == 0) {
        uint32_t ind_bno = alloc_block(fs);
        if (!ind_bno) return false;
        dir->i_block[12] = ind_bno;
        fresh = true;
    }

    uint8_t *ind = kmalloc(fs->block_size);
    if (!ind) return false;

    if (fresh) {
        memset(ind, 0, fs->block_size);
    } else if (!read_block(fs, dir->i_block[12], ind)) {
        kfree(ind);
        return false;
    }

    bool ok = false;
    uint32_t ptrs = fs->block_size / 4;
    for (uint32_t i = 0; i < ptrs; i++) {
        if (((uint32_t *)ind)[i] == 0) {
            ((uint32_t *)ind)[i] = bno;
            ok = write_block(fs, dir->i_block[12], ind);
            break;
        }
    }
    kfree(ind);
    return ok;
}

/* Validate an on-disk directory entry at p within a block ending at end.
   Guards against a corrupt or hostile filesystem: the 8-byte header must fit,
   rec_len must be large enough to hold the (4-byte aligned) name, and must not
   advance p past the end of the block.  Returns false for an invalid or
   terminating entry, which callers treat as end-of-block. */
static bool dirent_valid(const uint8_t *p, const uint8_t *end)
{
    if (p > end || (uint64_t)(end - p) < 8U) return false;
    const ext2_dirent_t *de = (const ext2_dirent_t *)p;
    uint32_t min_len = (uint32_t)(8U + (((uint32_t)de->name_len + 3U) & ~3U));
    if (de->rec_len < min_len) return false;
    if ((uint64_t)de->rec_len > (uint64_t)(end - p)) return false;
    return true;
}

/* Add a directory entry to dir_ino.  Returns true on success. */
static bool dir_add_entry(ext2_fs_t *fs, uint32_t dir_ino,
                          const char *name, uint32_t child_ino, uint8_t ftype)
{
    uint8_t  name_len = (uint8_t)strlen(name);
    uint32_t needed   = (uint32_t)(8 + ((name_len + 3) & ~3U));

    ext2_inode_t dir_inode;
    if (!read_inode(fs, dir_ino, &dir_inode)) return false;

    uint8_t *blk = kmalloc(fs->block_size);
    if (!blk) return false;

    /* Search existing blocks for slack space. */
    uint32_t nblocks = dir_block_count(fs, &dir_inode);
    for (uint32_t b = 0; b < nblocks; b++) {
        uint32_t bno = dir_block_at(fs, &dir_inode, b);
        if (bno == 0) break;
        if (!read_block(fs, bno, blk)) continue;

        uint8_t *p = blk;
        uint8_t *end = blk + fs->block_size;
        while (p < end) {
            ext2_dirent_t *de = (ext2_dirent_t *)p;
            if (!dirent_valid(p, end)) break;
            uint32_t actual = (uint32_t)(8 + ((de->name_len + 3) & ~3U));
            if (de->inode == 0 && de->rec_len >= needed) {
                /* Reuse a deleted slot. */
                de->inode     = child_ino;
                de->name_len  = name_len;
                de->file_type = ftype;
                memcpy(de->name, name, name_len);
                write_block(fs, bno, blk);
                kfree(blk);
                return true;
            }
            /* Check if last entry has enough slack. */
            uint8_t *next = p + de->rec_len;
            if (next >= end && de->inode != 0) {
                uint32_t slack = de->rec_len - actual;
                if (slack >= needed) {
                    /* Shrink current, append new entry. */
                    de->rec_len = (uint16_t)actual;
                    ext2_dirent_t *ne = (ext2_dirent_t *)(p + actual);
                    ne->inode     = child_ino;
                    ne->rec_len   = (uint16_t)slack;
                    ne->name_len  = name_len;
                    ne->file_type = ftype;
                    memcpy(ne->name, name, name_len);
                    write_block(fs, bno, blk);
                    kfree(blk);
                    return true;
                }
            }
            p += de->rec_len;
        }
    }

    /* Need a new block for the directory. */
    uint32_t new_bno = alloc_block(fs);
    if (!new_bno) { kfree(blk); return false; }

    memset(blk, 0, fs->block_size);
    ext2_dirent_t *ne = (ext2_dirent_t *)blk;
    ne->inode     = child_ino;
    ne->rec_len   = (uint16_t)fs->block_size;
    ne->name_len  = name_len;
    ne->file_type = ftype;
    memcpy(ne->name, name, name_len);
    write_block(fs, new_bno, blk);
    kfree(blk);

    /* Attach new block to the directory inode.  dir_block_append grows into the
       indirect block once the twelve direct slots are used. */
    if (!dir_block_append(fs, &dir_inode, new_bno)) {
        free_block(fs, new_bno);
        return false;
    }
    dir_inode.i_size += fs->block_size;
    /* Recomputed rather than incremented: appending may also have allocated the
       indirect block, which counts toward i_blocks too. */
    dir_inode.i_blocks = count_inode_blocks(fs, &dir_inode) *
                         (fs->block_size / 512);
    write_inode(fs, dir_ino, &dir_inode);
    return true;
}

/* Remove a directory entry by name.  Sets inode=0 (soft delete). */
/* True if `dir_inode` holds nothing but "." and "..".  Used by ext2_rmdir, which
   must refuse a populated directory rather than orphan its contents. */
static bool dir_is_empty(ext2_fs_t *fs, const ext2_inode_t *dir_inode)
{
    uint8_t *blk = kmalloc(fs->block_size);
    if (!blk) return false;

    bool empty = true;
    uint32_t nblocks = dir_block_count(fs, dir_inode);
    for (uint32_t b = 0; b < nblocks && empty; b++) {
        uint32_t bno = dir_block_at(fs, dir_inode, b);
        if (bno == 0) break;
        if (!read_block(fs, bno, blk)) continue;

        uint8_t *p = blk, *end = blk + fs->block_size;
        while (p < end) {
            ext2_dirent_t *de = (ext2_dirent_t *)p;
            if (!dirent_valid(p, end)) break;
            if (de->inode != 0) {
                bool dot    = (de->name_len == 1 && de->name[0] == '.');
                bool dotdot = (de->name_len == 2 && de->name[0] == '.' &&
                               de->name[1] == '.');
                if (!dot && !dotdot) { empty = false; break; }
            }
            p += de->rec_len;
        }
    }
    kfree(blk);
    return empty;
}

static bool dir_remove_entry(ext2_fs_t *fs, uint32_t dir_ino, const char *name)
{
    uint8_t   name_len = (uint8_t)strlen(name);
    ext2_inode_t dir_inode;
    if (!read_inode(fs, dir_ino, &dir_inode)) return false;

    uint8_t *blk = kmalloc(fs->block_size);
    if (!blk) return false;

    uint32_t nblocks = dir_block_count(fs, &dir_inode);
    for (uint32_t b = 0; b < nblocks; b++) {
        uint32_t bno = dir_block_at(fs, &dir_inode, b);
        if (bno == 0) break;
        if (!read_block(fs, bno, blk)) continue;

        uint8_t *p = blk, *end = blk + fs->block_size;
        while (p < end) {
            ext2_dirent_t *de = (ext2_dirent_t *)p;
            if (!dirent_valid(p, end)) break;
            if (de->inode != 0 && de->name_len == name_len &&
                memcmp(de->name, name, name_len) == 0) {
                de->inode = 0;
                write_block(fs, bno, blk);
                kfree(blk);
                return true;
            }
            p += de->rec_len;
        }
    }
    kfree(blk);
    return false;
}

/* ---- Public API ----------------------------------------------------------- */

ext2_fs_t *ext2_mount(blkdev_t *dev, uint64_t part_offset_lba)
{
    dmap_base = vmm_direct_map_base();

    /* Read superblock: always at byte offset 1024, i.e. LBA 2 in the partition
       (assuming 512-byte sectors and the partition starts at part_offset_lba). */
    uint64_t sb_phys = pmm_alloc_page();
    if (sb_phys == PMM_ALLOC_FAILED) return NULL;
    void *sb_virt = pv(sb_phys);
    bool ok = blkdev_read(dev, part_offset_lba + 2, 2, sb_virt);
    if (!ok) { pmm_free_page(sb_phys); return NULL; }

    ext2_super_t sb;
    memcpy(&sb, sb_virt, sizeof(sb));
    pmm_free_page(sb_phys);

    if (sb.s_magic != EXT2_SUPER_MAGIC) return NULL;

    /* read_block/write_block bounce through a single 4 KiB PMM page, so a block
       size larger than a page would DMA/memcpy past it into adjacent physical
       memory.  Reject anything outside the supported 1024..4096 range (the rest
       of the driver also assumes 1024-byte blocks). s_log_block_size is clamped
       so the shift cannot overflow. */
    if (sb.s_log_block_size > 2U) return NULL;   /* >4096-byte blocks */
    uint32_t block_size = 1024U << sb.s_log_block_size;

    ext2_fs_t *fs = kmalloc(sizeof(ext2_fs_t));
    if (!fs) return NULL;
    fs->scratch = kmalloc(block_size);
    if (!fs->scratch) { kfree(fs); return NULL; }

    fs->dev              = dev;
    fs->part_lba         = part_offset_lba;
    fs->block_size       = block_size;
    fs->inodes_per_group = sb.s_inodes_per_group;
    fs->blocks_per_group = sb.s_blocks_per_group;
    fs->inode_size       = (sb.s_rev_level >= 1) ? sb.s_inode_size : 128U;
    fs->first_data_block = sb.s_first_data_block;
    fs->bgd_block        = (block_size == 1024) ? 2U : 1U;
    memcpy(&fs->cached_sb, &sb, sizeof(ext2_super_t));

    return fs;
}

void ext2_unmount(ext2_fs_t *fs)
{
    if (!fs) return;
    kfree(fs->scratch);
    kfree(fs);
}

/* Walk a directory block to find `name` (length `name_len`).
   Returns inode number or 0 if not found. */
static uint32_t dir_find_in_block(const uint8_t *block, uint32_t block_size,
                                  const char *name, uint8_t name_len)
{
    const uint8_t *p   = block;
    const uint8_t *end = block + block_size;
    while (p < end) {
        const ext2_dirent_t *de = (const ext2_dirent_t *)p;
        if (!dirent_valid(p, end)) break;
        if (de->inode != 0 && de->name_len == name_len &&
            memcmp(de->name, name, name_len) == 0) {
            return de->inode;
        }
        p += de->rec_len;
    }
    return 0;
}

bool ext2_lookup(ext2_fs_t *fs, const char *path, uint32_t *inode_out)
{
    if (!path || path[0] != '/') return false;

    uint32_t cur_ino = EXT2_ROOT_INO;
    const char *p = path + 1; /* skip leading '/' */

    while (*p) {
        /* Extract next component. */
        const char *slash = p;
        while (*slash && *slash != '/') ++slash;
        /* Measure in full width before narrowing.  This used to be assigned
           straight to a uint8_t, so a 256-character component had length 0: it
           was skipped as if it were an empty "//" (making "/a/<256 chars>"
           resolve to "/a"), and when it was the last component `slash + 1`
           stepped past the terminating NUL and the walk continued through
           whatever followed the string.  An ext2 name cannot exceed 255 bytes,
           so a longer component simply does not exist. */
        uint64_t comp_len = (uint64_t)(slash - p);
        if (comp_len > 255U) return false;
        uint8_t name_len = (uint8_t)comp_len;
        if (name_len == 0) { p = (*slash) ? slash + 1 : slash; continue; }

        /* Read current directory inode. */
        ext2_inode_t ino;
        if (!read_inode(fs, cur_ino, &ino)) return false;
        /* Only a directory has entries to search.  Without this the data blocks
           of a regular file were parsed as directory entries, so "/file/x"
           could resolve to whatever inode number the file's bytes happened to
           spell -- contents a user controls. */
        if ((ino.i_mode & 0xf000U) != EXT2_IMODE_DIR) return false;

        /* Search every block of the directory, direct and indirect. */
        uint32_t found = 0;
        uint32_t nblocks = dir_block_count(fs, &ino);
        for (uint32_t b = 0; b < nblocks && !found; ++b) {
            uint32_t bno = dir_block_at(fs, &ino, b);
            if (bno == 0) break;
            if (!read_block(fs, bno, fs->scratch)) return false;
            found = dir_find_in_block(fs->scratch, fs->block_size, p, name_len);
        }

        if (!found) return false;
        cur_ino = found;
        p = (*slash) ? slash + 1 : slash;
    }

    *inode_out = cur_ino;
    return true;
}

uint64_t ext2_file_size(ext2_fs_t *fs, uint32_t ino)
{
    ext2_inode_t inode;
    if (!read_inode(fs, ino, &inode)) return 0;
    return inode.i_size;
}

int64_t ext2_read(ext2_fs_t *fs, uint32_t ino, uint64_t off, void *buf, uint32_t size)
{
    ext2_inode_t inode;
    if (!read_inode(fs, ino, &inode)) return -1;

    uint64_t file_size = inode.i_size;
    if (off >= file_size) return 0;
    if (off + size > file_size) size = (uint32_t)(file_size - off);

    uint8_t *dst = (uint8_t *)buf;
    uint32_t remaining = size;
    uint64_t cur_off   = off;

    uint32_t ptrs = fs->block_size / 4;
    while (remaining > 0) {
        uint32_t block_idx = (uint32_t)(cur_off / fs->block_size);
        uint32_t block_off = (uint32_t)(cur_off % fs->block_size);

        uint32_t block_no;
        if (block_idx < 12) {
            block_no = inode.i_block[block_idx];
        } else if (block_idx < 12U + ptrs) {
            /* Singly indirect block. */
            uint32_t indir = inode.i_block[12];
            if (indir == 0) break;
            if (!read_block(fs, indir, fs->scratch)) return -1;
            block_no = ((uint32_t *)fs->scratch)[block_idx - 12U];
        } else if (block_idx < 12U + ptrs + ptrs * ptrs) {
            /* Doubly-indirect block. */
            uint32_t dbl_idx  = block_idx - 12U - ptrs;
            uint32_t l1_idx   = dbl_idx / ptrs;
            uint32_t l2_idx   = dbl_idx % ptrs;
            uint32_t dbl_bno  = inode.i_block[13];
            if (dbl_bno == 0) break;
            if (!read_block(fs, dbl_bno, fs->scratch)) return -1;
            uint32_t indir1 = ((uint32_t *)fs->scratch)[l1_idx];
            if (indir1 == 0) break;
            /* Reuse scratch — read the second-level indirect block */
            if (!read_block(fs, indir1, fs->scratch)) return -1;
            block_no = ((uint32_t *)fs->scratch)[l2_idx];
        } else {
            break; /* triply-indirect not supported */
        }

        uint32_t to_copy = fs->block_size - block_off;
        if (to_copy > remaining) to_copy = remaining;
        if (block_no == 0) {
            /* Sparse block — implicit zeros. */
            memset(dst, 0, to_copy);
        } else {
            if (!read_block(fs, block_no, fs->scratch)) return -1;
            memcpy(dst, fs->scratch + block_off, to_copy);
        }
        dst       += to_copy;
        cur_off   += to_copy;
        remaining -= to_copy;
    }

    return (int64_t)(size - remaining);
}

uint32_t ext2_lookup_ino(ext2_fs_t *fs, const char *path)
{
    uint32_t ino = 0;
    if (!ext2_lookup(fs, path, &ino)) return 0;
    return ino;
}

bool ext2_inode_is_dir(ext2_fs_t *fs, uint32_t ino)
{
    ext2_inode_t inode;
    if (!fs || !read_inode(fs, ino, &inode)) return false;
    return (inode.i_mode & 0xf000U) == EXT2_IMODE_DIR;
}

/* Resolve the directory a new name is about to be added to.  ext2_lookup only
   insists that the components it walks *through* are directories; the last one
   may be anything, and here the last one is the parent.  Adding an entry to a
   regular file wrote a directory record over the start of its data (`touch
   /bin/uname/x` succeeded), so every caller that creates a name comes through
   here.  Returns 0 if the path is missing or is not a directory. */
static uint32_t lookup_parent_dir(ext2_fs_t *fs, const char *parent)
{
    uint32_t ino = ext2_lookup_ino(fs, parent);
    if (!ino || !ext2_inode_is_dir(fs, ino)) return 0;
    return ino;
}

static uint32_t list_dir_block(const uint8_t *block, uint32_t block_size,
                                char *buf, uint32_t bufsz, uint32_t written,
                                uint32_t flags)
{
    const uint8_t *p   = block;
    const uint8_t *end = block + block_size;
    while (p < end) {
        const ext2_dirent_t *de = (const ext2_dirent_t *)p;
        if (!dirent_valid(p, end)) break;
        if (de->inode != 0 && de->name_len > 0) {
            bool is_dot = (de->name_len == 1 && de->name[0] == '.');
            bool is_dotdot = (de->name_len == 2 &&
                              de->name[0] == '.' && de->name[1] == '.');
            if ((is_dot || is_dotdot) && !(flags & 1u)) {
                p += de->rec_len;
                continue;
            }
            uint8_t nlen = de->name_len;
            if (written + nlen + 1 < bufsz) {
                memcpy(buf + written, de->name, nlen);
                written += nlen;
                buf[written++] = '\n';
            }
        }
        p += de->rec_len;
    }
    return written;
}

uint32_t ext2_list_dir(ext2_fs_t *fs, uint32_t dir_ino,
                       char *buf, uint32_t bufsz, uint32_t flags)
{
    if (!buf || bufsz == 0) return 0;
    ext2_inode_t inode;
    if (!read_inode(fs, dir_ino, &inode)) return 0;

    uint32_t written = 0;
    uint32_t nblocks = dir_block_count(fs, &inode);
    for (uint32_t b = 0; b < nblocks; ++b) {
        uint32_t bno = dir_block_at(fs, &inode, b);
        if (bno == 0) break;
        if (!read_block(fs, bno, fs->scratch)) break;
        written = list_dir_block(fs->scratch, fs->block_size, buf, bufsz, written, flags);
    }
    if (written < bufsz) buf[written] = '\0';
    return written;}

/* ---- Write API ------------------------------------------------------------- */

int64_t ext2_write(ext2_fs_t *fs, uint32_t ino, uint64_t off,
                   const void *buf, uint32_t size)
{
    if (!fs || ino == 0 || size == 0) return -1;
    ext2_inode_t inode;
    if (!read_inode(fs, ino, &inode)) return -1;

    const uint8_t *src = (const uint8_t *)buf;
    uint32_t written = 0;

    uint8_t *blkbuf = kmalloc(fs->block_size);
    if (!blkbuf) return -1;

    while (written < size) {
        uint32_t block_idx  = (uint32_t)((off + written) / fs->block_size);
        uint32_t block_off  = (uint32_t)((off + written) % fs->block_size);
        uint32_t to_write   = fs->block_size - block_off;
        if (to_write > size - written) to_write = size - written;

        uint32_t ptrs_per_block = fs->block_size / 4;
        uint32_t bno;

        if (block_idx < 12) {
            bno = inode.i_block[block_idx];
            if (bno == 0) {
                bno = alloc_block(fs);
                if (!bno) break;
                inode.i_block[block_idx] = bno;
            }
        } else if (block_idx < 12 + ptrs_per_block) {
            uint32_t indir_idx = block_idx - 12;
            if (inode.i_block[12] == 0) {
                uint32_t indir_bno = alloc_block(fs);
                if (!indir_bno) break;
                memset(blkbuf, 0, fs->block_size);
                if (!write_block(fs, indir_bno, blkbuf)) break;
                inode.i_block[12] = indir_bno;
            }
            uint32_t *indir_buf = (uint32_t *)kmalloc(fs->block_size);
            if (!indir_buf) break;
            if (!read_block(fs, inode.i_block[12], (uint8_t *)indir_buf)) {
                kfree(indir_buf); break;
            }
            bno = indir_buf[indir_idx];
            if (bno == 0) {
                bno = alloc_block(fs);
                if (!bno) { kfree(indir_buf); break; }
                indir_buf[indir_idx] = bno;
                if (!write_block(fs, inode.i_block[12], (uint8_t *)indir_buf)) {
                    kfree(indir_buf); break;
                }
            }
            kfree(indir_buf);
        } else if (block_idx < 12 + ptrs_per_block + ptrs_per_block * ptrs_per_block) {
            /* Doubly-indirect block. */
            uint32_t dbl_idx = block_idx - 12 - ptrs_per_block;
            uint32_t l1_idx  = dbl_idx / ptrs_per_block;
            uint32_t l2_idx  = dbl_idx % ptrs_per_block;
            /* Allocate top-level doubly-indirect block if needed. */
            if (inode.i_block[13] == 0) {
                uint32_t dbl_bno = alloc_block(fs);
                if (!dbl_bno) break;
                memset(blkbuf, 0, fs->block_size);
                if (!write_block(fs, dbl_bno, blkbuf)) break;
                inode.i_block[13] = dbl_bno;
            }
            uint32_t *l1_buf = (uint32_t *)kmalloc(fs->block_size);
            if (!l1_buf) break;
            if (!read_block(fs, inode.i_block[13], (uint8_t *)l1_buf)) {
                kfree(l1_buf); break;
            }
            /* Allocate second-level indirect block if needed. */
            if (l1_buf[l1_idx] == 0) {
                uint32_t l1_bno = alloc_block(fs);
                if (!l1_bno) { kfree(l1_buf); break; }
                memset(blkbuf, 0, fs->block_size);
                if (!write_block(fs, l1_bno, blkbuf)) { kfree(l1_buf); break; }
                l1_buf[l1_idx] = l1_bno;
                if (!write_block(fs, inode.i_block[13], (uint8_t *)l1_buf)) {
                    kfree(l1_buf); break;
                }
            }
            uint32_t l1_bno = l1_buf[l1_idx];
            kfree(l1_buf);
            uint32_t *l2_buf = (uint32_t *)kmalloc(fs->block_size);
            if (!l2_buf) break;
            if (!read_block(fs, l1_bno, (uint8_t *)l2_buf)) {
                kfree(l2_buf); break;
            }
            bno = l2_buf[l2_idx];
            if (bno == 0) {
                bno = alloc_block(fs);
                if (!bno) { kfree(l2_buf); break; }
                l2_buf[l2_idx] = bno;
                if (!write_block(fs, l1_bno, (uint8_t *)l2_buf)) {
                    kfree(l2_buf); break;
                }
            }
            kfree(l2_buf);
        } else {
            break; /* triply-indirect not supported */
        }

        if (block_off > 0 || to_write < fs->block_size) {
            if (!read_block(fs, bno, blkbuf)) break;
        } else {
            memset(blkbuf, 0, fs->block_size);
        }
        memcpy(blkbuf + block_off, src + written, to_write);
        if (!write_block(fs, bno, blkbuf)) break;

        written += to_write;
    }
    kfree(blkbuf);

    if (written > 0) {
        uint64_t new_end = off + written;
        if (new_end > inode.i_size) {
            inode.i_size = (uint32_t)new_end;
            /* i_blocks counts 512-byte units of *allocated* blocks, metadata
               included -- see count_inode_blocks. */
            inode.i_blocks = count_inode_blocks(fs, &inode) *
                             (fs->block_size / 512);
        }
        write_inode(fs, ino, &inode);
    }
    return (int64_t)written;
}

/* Count every filesystem block this inode owns: data blocks plus the indirect
   blocks that point at them.  i_blocks is in 512-byte units and must include
   metadata, which is what e2fsck checks it against.

   The old calculation counted *pointer slots in the inode* -- twelve direct
   plus one indirect plus one doubly-indirect, so at most 14 -- which is right
   only for a file that fits in the direct blocks.  Anything larger was wrong by
   orders of magnitude (a 1 MiB file with 1 KiB blocks reported 14 blocks
   instead of ~1028), and e2fsck flags every such inode. */
static uint32_t count_inode_blocks(ext2_fs_t *fs, const ext2_inode_t *inode)
{
    uint32_t ptrs = fs->block_size / 4;
    uint32_t n = 0;

    for (int b = 0; b < 12; b++) {
        if (inode->i_block[b]) n++;
    }

    if (inode->i_block[12]) {
        n++;                                  /* the indirect block itself */
        uint8_t *ind = kmalloc(fs->block_size);
        if (ind) {
            if (read_block(fs, inode->i_block[12], ind)) {
                for (uint32_t i = 0; i < ptrs; i++) {
                    if (((uint32_t *)ind)[i]) n++;
                }
            }
            kfree(ind);
        }
    }

    if (inode->i_block[13]) {
        n++;                                  /* the doubly-indirect block */
        uint8_t *dbl = kmalloc(fs->block_size);
        if (dbl) {
            if (read_block(fs, inode->i_block[13], dbl)) {
                uint8_t *ind = kmalloc(fs->block_size);
                for (uint32_t i = 0; i < ptrs; i++) {
                    uint32_t ibno = ((uint32_t *)dbl)[i];
                    if (!ibno) continue;
                    n++;                      /* each second-level block */
                    if (ind && read_block(fs, ibno, ind)) {
                        for (uint32_t j = 0; j < ptrs; j++) {
                            if (((uint32_t *)ind)[j]) n++;
                        }
                    }
                }
                if (ind) kfree(ind);
            }
            kfree(dbl);
        }
    }

    return n;
}

/* Free every block a singly-indirect block points at, then the block itself. */
static void free_indirect(ext2_fs_t *fs, uint32_t indir_bno)
{
    if (!indir_bno) return;
    uint8_t *indir = kmalloc(fs->block_size);
    if (indir) {
        if (read_block(fs, indir_bno, indir)) {
            uint32_t ptrs = fs->block_size / 4;
            for (uint32_t i = 0; i < ptrs; i++) {
                uint32_t bno = ((uint32_t *)indir)[i];
                if (bno) free_block(fs, bno);
            }
        }
        kfree(indir);
    }
    free_block(fs, indir_bno);
}

/* Release every data block owned by `inode` and zero its block pointers.
   Covers the 12 direct blocks, the singly-indirect block, and the
   doubly-indirect tree.  The doubly-indirect case used to be skipped by both
   truncate and unlink even though ext2_write allocates it, so every file over
   ~268 KiB leaked its blocks permanently.  Triple-indirect is not supported by
   ext2_write either, so there is nothing to free at i_block[14]. */
static void free_inode_blocks(ext2_fs_t *fs, ext2_inode_t *inode)
{
    for (int b = 0; b < 12; b++) {
        if (inode->i_block[b]) {
            free_block(fs, inode->i_block[b]);
            inode->i_block[b] = 0;
        }
    }

    free_indirect(fs, inode->i_block[12]);
    inode->i_block[12] = 0;

    if (inode->i_block[13]) {
        uint8_t *dbl = kmalloc(fs->block_size);
        if (dbl) {
            if (read_block(fs, inode->i_block[13], dbl)) {
                uint32_t ptrs = fs->block_size / 4;
                for (uint32_t i = 0; i < ptrs; i++)
                    free_indirect(fs, ((uint32_t *)dbl)[i]);
            }
            kfree(dbl);
        }
        free_block(fs, inode->i_block[13]);
        inode->i_block[13] = 0;
    }
}

bool ext2_truncate(ext2_fs_t *fs, uint32_t ino)
{
    if (!fs || ino < 2) return false;
    ext2_inode_t inode;
    if (!read_inode(fs, ino, &inode)) return false;
    /* Truncating a directory frees the blocks holding "." and ".." and every
       entry in it: the directory then lists as empty while all its files stay
       allocated and unreachable.  That is how `cp file /bin` emptied /bin. */
    if ((inode.i_mode & 0xf000U) == EXT2_IMODE_DIR) return false;

    free_inode_blocks(fs, &inode);
    inode.i_size   = 0;
    inode.i_blocks = 0;
    return write_inode(fs, ino, &inode);
}

uint32_t ext2_create(ext2_fs_t *fs, const char *path, uint32_t uid, uint32_t gid)
{
    if (!fs || !path) return 0;
    char parent[PATH_SPLIT_MAX], name[PATH_SPLIT_MAX];
    if (!path_split(path, parent, name)) return 0;

    uint32_t parent_ino = lookup_parent_dir(fs, parent);
    if (!parent_ino) return 0;

    /* Check if already exists. */
    if (ext2_lookup_ino(fs, path)) return 0;

    uint32_t ino = alloc_inode(fs);
    if (!ino) return 0;

    ext2_inode_t inode;
    memset(&inode, 0, sizeof(inode));
    inode.i_mode        = EXT2_IMODE_REG | 0644U;
    inode.i_uid         = (uint16_t)uid;
    inode.i_gid         = (uint16_t)gid;
    inode.i_links_count = 1;
    inode.i_size        = 0;
    if (!write_inode(fs, ino, &inode)) { free_inode(fs, ino); return 0; }

    if (!dir_add_entry(fs, parent_ino, name, ino, 1 /* EXT2_FT_REG_FILE */)) {
        free_inode(fs, ino);
        return 0;
    }
    return ino;
}

uint32_t ext2_mkdir(ext2_fs_t *fs, const char *path, uint32_t uid, uint32_t gid)
{
    if (!fs || !path) return 0;
    char parent[PATH_SPLIT_MAX], name[PATH_SPLIT_MAX];
    if (!path_split(path, parent, name)) return 0;

    uint32_t parent_ino = lookup_parent_dir(fs, parent);
    if (!parent_ino) return 0;

    if (ext2_lookup_ino(fs, path)) return 0; /* already exists */

    uint32_t ino = alloc_inode(fs);
    if (!ino) return 0;

    ext2_inode_t inode;
    memset(&inode, 0, sizeof(inode));
    inode.i_mode        = EXT2_IMODE_DIR | 0755U;
    inode.i_uid         = (uint16_t)uid;
    inode.i_gid         = (uint16_t)gid;
    inode.i_links_count = 2; /* . and parent */
    if (!write_inode(fs, ino, &inode)) { free_inode(fs, ino); return 0; }

    /* Add . and .. into the new directory. */
    if (!dir_add_entry(fs, ino, ".", ino, 2 /* EXT2_FT_DIR */) ||
        !dir_add_entry(fs, ino, "..", parent_ino, 2)) {
        free_inode(fs, ino);
        return 0;
    }

    /* Add entry in parent. */
    if (!dir_add_entry(fs, parent_ino, name, ino, 2)) {
        free_inode(fs, ino);
        return 0;
    }

    /* Increment parent link count for the new subdir. */
    ext2_inode_t par;
    if (read_inode(fs, parent_ino, &par)) {
        par.i_links_count++;
        write_inode(fs, parent_ino, &par);
    }
    bgd_adjust_dirs(fs, ino, +1);

    return ino;
}

bool ext2_unlink(ext2_fs_t *fs, const char *path)
{
    if (!fs || !path) return false;
    char parent[PATH_SPLIT_MAX], name[PATH_SPLIT_MAX];
    if (!path_split(path, parent, name)) return false;

    uint32_t parent_ino = ext2_lookup_ino(fs, parent);
    uint32_t ino        = ext2_lookup_ino(fs, path);
    if (!parent_ino || !ino) return false;

    ext2_inode_t inode;
    if (!read_inode(fs, ino, &inode)) return false;

    /* Unlinking a directory this way corrupted the filesystem: the link count
       went 2 -> 1 rather than to zero, "." and ".." were left behind, the
       parent's link count was never decremented, and every block the directory
       owned was leaked.  Directories go through ext2_rmdir. */
    if ((inode.i_mode & 0xf000U) == EXT2_IMODE_DIR) return false;

    if (inode.i_links_count > 0) inode.i_links_count--;

    if (inode.i_links_count == 0) {
        free_inode_blocks(fs, &inode);
        inode.i_size   = 0;
        inode.i_blocks = 0;
        write_inode(fs, ino, &inode);
        free_inode(fs, ino);
    } else {
        write_inode(fs, ino, &inode);
    }

    return dir_remove_entry(fs, parent_ino, name);
}

/* Remove an empty directory: drop its entry from the parent, release its blocks
   and inode, and give the parent back the link that "." held. */
bool ext2_rmdir(ext2_fs_t *fs, const char *path)
{
    if (!fs || !path) return false;
    char parent[PATH_SPLIT_MAX], name[PATH_SPLIT_MAX];
    if (!path_split(path, parent, name)) return false;

    uint32_t parent_ino = ext2_lookup_ino(fs, parent);
    uint32_t ino        = ext2_lookup_ino(fs, path);
    if (!parent_ino || !ino) return false;
    if (ino == EXT2_ROOT_INO) return false;   /* never remove / */

    ext2_inode_t inode;
    if (!read_inode(fs, ino, &inode)) return false;
    if ((inode.i_mode & 0xf000U) != EXT2_IMODE_DIR) return false;
    if (!dir_is_empty(fs, &inode)) return false;

    if (!dir_remove_entry(fs, parent_ino, name)) return false;

    free_inode_blocks(fs, &inode);
    inode.i_size        = 0;
    inode.i_blocks      = 0;
    inode.i_links_count = 0;
    write_inode(fs, ino, &inode);
    free_inode(fs, ino);
    bgd_adjust_dirs(fs, ino, -1);

    /* The child's ".." no longer references the parent. */
    ext2_inode_t pinode;
    if (read_inode(fs, parent_ino, &pinode)) {
        if (pinode.i_links_count > 0) pinode.i_links_count--;
        write_inode(fs, parent_ino, &pinode);
    }
    return true;
}

bool ext2_rename(ext2_fs_t *fs, const char *old_path, const char *new_path)
{
    if (!fs || !old_path || !new_path) return false;

    uint32_t src_ino = ext2_lookup_ino(fs, old_path);
    if (!src_ino) return false;

    /* Rename onto self is always a no-op. */
    uint32_t early_dst = ext2_lookup_ino(fs, new_path);
    if (early_dst && early_dst == src_ino) return true;

    char src_parent[PATH_SPLIT_MAX], src_name[PATH_SPLIT_MAX];
    char dst_parent[PATH_SPLIT_MAX], dst_name[PATH_SPLIT_MAX];
    if (!path_split(old_path, src_parent, src_name)) return false;
    if (!path_split(new_path, dst_parent, dst_name)) return false;

    uint32_t src_parent_ino = ext2_lookup_ino(fs, src_parent);
    uint32_t dst_parent_ino = lookup_parent_dir(fs, dst_parent);
    if (!src_parent_ino || !dst_parent_ino) return false;

    ext2_inode_t src_inode;
    if (!read_inode(fs, src_ino, &src_inode)) return false;
    uint8_t ftype = ((src_inode.i_mode & 0xF000u) == 0x4000u) ? 2 : 1;

    /* A directory cannot be moved into itself or anything beneath it.  Doing so
       links the directory under one of its own descendants and then removes the
       only entry that reached it from the root: `mv /t /t/s/x` left the whole
       subtree allocated and unreachable.  Both paths are normalized absolute
       paths (vfs_resolve), there are no symlinks and no hard links to
       directories, so "new_path lies under old_path" is exactly "old_path is a
       prefix of new_path ending at a component boundary". */
    if (ftype == 2) {
        uint64_t old_len = strlen(old_path);
        if (strlen(new_path) >= old_len &&
            memcmp(new_path, old_path, old_len) == 0 &&
            (new_path[old_len] == '/' || new_path[old_len] == '\0'))
            return false;
    }

    /* If dest exists, remove it (files only; refuse to overwrite a dir). */
    uint32_t dst_ino = ext2_lookup_ino(fs, new_path);
    if (dst_ino) {
        ext2_inode_t dst_inode;
        if (!read_inode(fs, dst_ino, &dst_inode)) return false;
        if ((dst_inode.i_mode & 0xF000u) == 0x4000u) return false;
        ext2_unlink(fs, new_path);
    }

    if (!dir_add_entry(fs, dst_parent_ino, dst_name, src_ino, ftype)) return false;
    if (!dir_remove_entry(fs, src_parent_ino, src_name)) {
        dir_remove_entry(fs, dst_parent_ino, dst_name);
        return false;
    }

    /* Update ".." inside a moved directory when parent changes. */
    if (ftype == 2 && src_parent_ino != dst_parent_ino) {
        uint8_t *blk = kmalloc(fs->block_size);
        if (blk) {
            uint32_t nblocks = dir_block_count(fs, &src_inode);
            for (uint32_t b = 0; b < nblocks; b++) {
                uint32_t bno = dir_block_at(fs, &src_inode, b);
                if (!bno) break;
                if (!read_block(fs, bno, blk)) continue;
                uint8_t *p = blk, *end = blk + fs->block_size;
                bool updated = false;
                while (p < end) {
                    ext2_dirent_t *de = (ext2_dirent_t *)p;
                    if (!dirent_valid(p, end)) break;
                    if (de->inode != 0 && de->name_len == 2 &&
                        de->name[0] == '.' && de->name[1] == '.') {
                        de->inode = dst_parent_ino;
                        write_block(fs, bno, blk);
                        updated = true;
                        break;
                    }
                    p += de->rec_len;
                }
                if (updated) break;
            }
            kfree(blk);
        }

        /* The moved directory's ".." is a link to its parent, so that link has
           moved too.  Leaving the counts alone made the old parent's count one
           too high for good and the new parent's one too low -- low enough that
           removing its other subdirectories could take it to zero while it
           still existed. */
        ext2_inode_t par;
        if (read_inode(fs, src_parent_ino, &par)) {
            if (par.i_links_count > 0) par.i_links_count--;
            write_inode(fs, src_parent_ino, &par);
        }
        if (read_inode(fs, dst_parent_ino, &par)) {
            par.i_links_count++;
            write_inode(fs, dst_parent_ino, &par);
        }
    }

    return true;
}

bool ext2_inode_stat(ext2_fs_t *fs, uint32_t ino, uint16_t *out_mode,
                     uint32_t *out_uid, uint32_t *out_gid)
{
    ext2_inode_t inode;
    if (!read_inode(fs, ino, &inode)) return false;
    if (out_mode) *out_mode = inode.i_mode;
    if (out_uid)  *out_uid  = inode.i_uid;
    if (out_gid)  *out_gid  = inode.i_gid;
    return true;
}

bool ext2_stat_full(ext2_fs_t *fs, uint32_t ino, ext2_stat_t *out)
{
    ext2_inode_t inode;
    if (!read_inode(fs, ino, &inode)) return false;
    out->mode  = inode.i_mode;
    out->nlink = inode.i_links_count;
    out->uid   = inode.i_uid;
    out->gid   = inode.i_gid;
    out->size  = inode.i_size;
    out->mtime = inode.i_mtime;
    return true;
}

int ext2_chmod(ext2_fs_t *fs, const char *path, uint16_t mode)
{
    if (!fs || !path) return -1;
    uint32_t ino = ext2_lookup_ino(fs, path);
    if (!ino) return -1;
    ext2_inode_t inode;
    if (!read_inode(fs, ino, &inode)) return -1;
    inode.i_mode = (uint16_t)((inode.i_mode & 0xf000U) | (mode & 0xfffU));
    return write_inode(fs, ino, &inode) ? 0 : -1;
}

bool ext2_inode_chown(ext2_fs_t *fs, uint32_t ino, uint32_t uid, uint32_t gid)
{
    ext2_inode_t inode;
    if (!read_inode(fs, ino, &inode)) return false;
    inode.i_uid = (uint16_t)uid;
    inode.i_gid = (uint16_t)gid;
    return write_inode(fs, ino, &inode);
}

void ext2_disk_stats(ext2_fs_t *fs, uint64_t *total_bytes, uint64_t *free_bytes)
{
    if (!fs) { *total_bytes = 0; *free_bytes = 0; return; }
    *total_bytes = (uint64_t)fs->cached_sb.s_blocks_count * fs->block_size;
    *free_bytes  = (uint64_t)fs->cached_sb.s_free_blocks_count * fs->block_size;
}
