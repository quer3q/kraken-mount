/* src/netfs/ntfs.rs's NTFS API over libntfs-3g (NTFS-3G, GPL-2.0-or-later). Device ops, the read-only
 * mount before a read-write one, the write preflight and rename by link/unlink with rollback follow
 * ps5-web-file-manager's src/ntfs.c (owendswang, GPL-3.0-or-later). libntfs-3g is not thread-safe:
 * every call takes the volume's mutex. Errors are -errno. */
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/disk.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>

#include <ntfs-3g/attrib.h>
#include <ntfs-3g/device.h>
#include <ntfs-3g/dir.h>
#include <ntfs-3g/inode.h>
#include <ntfs-3g/logging.h>
#include <ntfs-3g/ntfstime.h>
#include <ntfs-3g/unistr.h>
#include <ntfs-3g/volume.h>

#include "bdev.h"

/* Layouts shared with ntfs.rs (NtfsStat, NtfsInfo). */
typedef struct kntfs_stat {
  uint64_t inode, size, alloc;
  int64_t crtime, mtime, atime;
  uint32_t attrs, nlink;
  int is_dir;
} kntfs_stat_t;

typedef struct kntfs_info {
  char label[128];
  uint64_t serial, total_bytes;
  uint32_t cluster_size, mft_record_size;
  uint8_t ver_major, ver_minor;
  int dirty;
} kntfs_info_t;

typedef int (*kntfs_dir_cb)(void *ctx, const char *name, const kntfs_stat_t *st);

typedef struct kntfs_vol kntfs_vol_t;

/* An open file: read (kntfs_open) or written (kntfs_create). */
typedef struct kntfs_file {
  kntfs_vol_t *v;
  ntfs_inode *ni;
  ntfs_attr *na;
  uint64_t size, pos;
  struct kntfs_file *next;
} kntfs_file_t;

struct kntfs_vol {
  pthread_mutex_t lock;
  bdev_t *b;
  ntfs_volume *vol; /* NULL only after a failed remount */
  int write_on;     /* the write switch; the mount may stay read-write until the last handle closes */
  kntfs_file_t *open;
  char why[128];    /* why writing is refused, "" when it isn't */
  kntfs_info_t info;
  int64_t pos;      /* the device's seek position */
};

static int neg(void) { return errno > 0 ? -errno : -EIO; }

/* ---- device ops over the bdev ---- */

/* bdev_flush is an fsync, which a raw disk ignores: ask the drive to empty its write cache. */
static int flush_cache(kntfs_vol_t *v) {
  char path[320];
  snprintf(path, sizeof path, "%s", bdev_path(v->b));
  char *at = strrchr(path, '@'); /* a slice is "<node>@<offset>" */
  if (at) *at = 0;
  int fd = open(path, O_RDWR);
  if (fd < 0) return -1;
  int rc = ioctl(fd, DIOCGFLUSH);
  int e = errno;
  close(fd);
  errno = e;
  return rc && e != EOPNOTSUPP && e != ENOTTY ? -1 : 0;
}

static int dev_sync(struct ntfs_device *d) {
  kntfs_vol_t *v = d->d_private;
  if (NDevReadOnly(d) || !NDevDirty(d)) return 0;
  if (bdev_flush(v->b) || flush_cache(v)) {
    if (!errno) errno = EIO;
    return -1;
  }
  NDevClearDirty(d);
  return 0;
}

static int dev_open(struct ntfs_device *d, int flags) {
  kntfs_vol_t *v = d->d_private;
  if ((flags & O_ACCMODE) == O_RDONLY) {
    NDevSetReadOnly(d);
  } else {
    int rc = bdev_enable_write(v->b);
    if (rc) { errno = -rc; return -1; }
    NDevClearReadOnly(d);
  }
  NDevSetOpen(d);
  v->pos = 0;
  return 0;
}

static int dev_close(struct ntfs_device *d) {
  int rc = dev_sync(d);
  NDevClearOpen(d);
  return rc;
}

static s64 dev_pread(struct ntfs_device *d, void *buf, s64 n, s64 off) {
  kntfs_vol_t *v = d->d_private;
  if (n < 0 || off < 0) { errno = EINVAL; return -1; }
  if (bdev_read(v->b, (uint64_t)off, buf, (size_t)n)) { errno = EIO; return -1; }
  return n;
}

static s64 dev_pwrite(struct ntfs_device *d, const void *buf, s64 n, s64 off) {
  kntfs_vol_t *v = d->d_private;
  if (NDevReadOnly(d)) { errno = EROFS; return -1; }
  if (n < 0 || off < 0) { errno = EINVAL; return -1; }
  NDevSetDirty(d);
  if (bdev_write(v->b, (uint64_t)off, buf, (size_t)n)) { errno = EIO; return -1; }
  return n;
}

static s64 dev_seek(struct ntfs_device *d, s64 off, int whence) {
  kntfs_vol_t *v = d->d_private;
  s64 base = whence == SEEK_SET ? 0 : whence == SEEK_CUR ? v->pos : whence == SEEK_END ? (s64)bdev_size(v->b) : -1;
  if (base < 0 || off < -base || (off > 0 && base > INT64_MAX - off)) { errno = EINVAL; return -1; }
  return v->pos = base + off;
}

static s64 dev_read(struct ntfs_device *d, void *buf, s64 n) {
  kntfs_vol_t *v = d->d_private;
  s64 got = dev_pread(d, buf, n, v->pos);
  if (got > 0) v->pos += got;
  return got;
}

static s64 dev_write(struct ntfs_device *d, const void *buf, s64 n) {
  kntfs_vol_t *v = d->d_private;
  s64 got = dev_pwrite(d, buf, n, v->pos);
  if (got > 0) v->pos += got;
  return got;
}

static int dev_stat(struct ntfs_device *d, struct stat *st) {
  kntfs_vol_t *v = d->d_private;
  memset(st, 0, sizeof *st);
  st->st_mode = S_IFBLK;
  st->st_size = (off_t)bdev_size(v->b);
  return 0;
}

static int dev_ioctl(struct ntfs_device *d, unsigned long req, void *arg) {
  kntfs_vol_t *v = d->d_private;
  if (req == DIOCGMEDIASIZE) { *(off_t *)arg = (off_t)bdev_size(v->b); return 0; }
  if (req == DIOCGSECTORSIZE) { *(u_int *)arg = bdev_sector_size(v->b); return 0; }
  errno = ENOTTY;
  return -1;
}

static struct ntfs_device_operations ops = {dev_open, dev_close, dev_seek, dev_read, dev_write,
                                            dev_pread, dev_pwrite, dev_sync, dev_stat, dev_ioctl};

/* ---- mounts ---- */

static pthread_once_t once = PTHREAD_ONCE_INIT;
static void init(void) {
  ntfs_set_char_encoding("UTF-8");
  ntfs_log_set_handler(ntfs_log_handler_null);
}

/* ponytail: no ntfs_create_lru_caches, so no path/inode cache can go stale under link/unlink; add it if
 * listing big folders gets slow. */
static ntfs_volume *mount_dev(kntfs_vol_t *v, ntfs_mount_flags flags) {
  struct ntfs_device *d = ntfs_device_alloc(bdev_path(v->b), 0, &ops, v);
  if (!d) return NULL;
  ntfs_volume *vol = ntfs_device_mount(d, flags);
  if (!vol) {
    int e = errno;
    ntfs_device_free(d);
    errno = e;
  } else {
    NVolClearCompression(vol); /* new files in a compressed folder stay plain: create preallocates their size */
  }
  return vol;
}

/* Unmount and mount again with flags; a failed read-write mount falls back to read-only. */
static int remount(kntfs_vol_t *v, ntfs_mount_flags flags) {
  ntfs_umount(v->vol, FALSE);
  errno = 0;
  v->vol = mount_dev(v, flags);
  if (v->vol) return 0;
  int rc = neg();
  if (!(flags & NTFS_MNT_RDONLY)) v->vol = mount_dev(v, NTFS_MNT_RDONLY | NTFS_MNT_FORENSIC);
  return rc;
}

static int writable(kntfs_vol_t *v) { return v->write_on && v->vol && !NVolReadOnly(v->vol); }

/* Metadata inodes, then the device (as the reference's sync_volume). */
static int sync_vol(ntfs_volume *vol) {
  ntfs_inode *meta[] = {vol->vol_ni, vol->lcnbmp_ni, vol->mft_ni, vol->mftmirr_ni};
  for (size_t i = 0; i < sizeof meta / sizeof *meta; i++)
    if (meta[i] && (NInoDirty(meta[i]) || NInoAttrListDirty(meta[i])) && ntfs_inode_sync(meta[i])) return neg();
  return dev_sync(vol->dev) ? neg() : 0;
}

/* Writing switched off and no handle left: back to a read-only mount. */
static void settle(kntfs_vol_t *v) {
  if (!v->open && !v->write_on && v->vol && !NVolReadOnly(v->vol)) remount(v, NTFS_MNT_RDONLY | NTFS_MNT_FORENSIC);
}

/* The reasons Windows would not want it written; checked on the read-only mount. */
static const char *unsafe(ntfs_volume *vol) {
  if (vol->flags & VOLUME_IS_DIRTY) return "not cleanly unmounted: run chkdsk on a PC";
  if (ntfs_volume_check_hiberfile(vol, 0) < 0) return "Windows Fast Startup / hibernation is on: shut Windows down fully";
  if (ntfs_volume_check_logfile(vol) < 0) return "Windows left unsaved changes on it: run chkdsk on a PC";
  return NULL;
}

int kntfs_mount(bdev_t *b, kntfs_vol_t **out, char *err, size_t errlen) {
  pthread_once(&once, init);
  kntfs_vol_t *v = calloc(1, sizeof *v);
  if (!v) { snprintf(err, errlen, "out of memory"); return -ENOMEM; }
  v->b = b;
  uint8_t boot[512];
  errno = 0;
  v->vol = bdev_read(b, 0, boot, sizeof boot) ? NULL : mount_dev(v, NTFS_MNT_RDONLY | NTFS_MNT_FORENSIC);
  if (!v->vol) {
    int rc = neg();
    snprintf(err, errlen, "ntfs-3g can't mount it: %s", strerror(-rc));
    free(v);
    return rc;
  }
  pthread_mutex_init(&v->lock, NULL);
  ntfs_volume *vol = v->vol;
  kntfs_info_t *i = &v->info;
  snprintf(i->label, sizeof i->label, "%s", vol->vol_name ? vol->vol_name : "");
  memcpy(&i->serial, boot + 0x48, sizeof i->serial); /* little-endian, as the host */
  i->total_bytes = (uint64_t)vol->nr_clusters * vol->cluster_size;
  i->cluster_size = vol->cluster_size;
  i->mft_record_size = vol->mft_record_size;
  i->ver_major = vol->major_ver;
  i->ver_minor = vol->minor_ver;
  i->dirty = !!(vol->flags & VOLUME_IS_DIRTY);
  const char *why = unsafe(vol);
  if (why) snprintf(v->why, sizeof v->why, "%s", why);
  *out = v;
  return 0;
}

/* The last handle is gone (ntfs.rs drops the volume after them). */
void kntfs_umount(kntfs_vol_t *v) {
  if (!v) return;
  if (v->vol) ntfs_umount(v->vol, FALSE);
  bdev_close(v->b);
  pthread_mutex_destroy(&v->lock);
  free(v);
}

void kntfs_get_info(kntfs_vol_t *v, kntfs_info_t *info) { *info = v->info; }

int kntfs_free_bytes(kntfs_vol_t *v, uint64_t *out) {
  pthread_mutex_lock(&v->lock);
  int rc = -EIO;
  if (v->vol && (NVolFreeSpaceKnown(v->vol) || !ntfs_volume_get_free_space(v->vol))) {
    *out = v->vol->free_clusters > 0 ? (uint64_t)v->vol->free_clusters * v->vol->cluster_size : 0;
    rc = 0;
  }
  pthread_mutex_unlock(&v->lock);
  return rc;
}

/* ---- reading ---- */

static void fill(ntfs_inode *ni, kntfs_stat_t *st) {
  memset(st, 0, sizeof *st);
  st->inode = ni->mft_no;
  st->is_dir = !!(ni->mrec->flags & MFT_RECORD_IS_DIRECTORY);
  st->size = st->is_dir ? 0 : (uint64_t)ni->data_size;
  st->alloc = (uint64_t)ni->allocated_size;
  st->crtime = ntfs2timespec(ni->creation_time).tv_sec;
  st->mtime = ntfs2timespec(ni->last_data_change_time).tv_sec;
  st->atime = ntfs2timespec(ni->last_access_time).tv_sec;
  st->attrs = le32_to_cpu(ni->flags);
  st->nlink = le16_to_cpu(ni->mrec->link_count);
}

/* A '/'-separated path from the volume root ("" is the root) to its MFT record number. */
int kntfs_lookup(kntfs_vol_t *v, const char *path, uint64_t *inode) {
  pthread_mutex_lock(&v->lock);
  int rc = -EIO;
  ntfs_inode *ni = v->vol ? ntfs_pathname_to_inode(v->vol, NULL, path) : NULL;
  if (ni) {
    *inode = ni->mft_no;
    rc = 0;
    ntfs_inode_close_final(ni);
  } else if (v->vol) {
    rc = neg();
  }
  pthread_mutex_unlock(&v->lock);
  return rc;
}

int kntfs_stat(kntfs_vol_t *v, uint64_t inode, kntfs_stat_t *st) {
  pthread_mutex_lock(&v->lock);
  int rc = -EIO;
  ntfs_inode *ni = v->vol ? ntfs_inode_open(v->vol, inode) : NULL;
  if (ni) {
    fill(ni, st);
    rc = 0;
    ntfs_inode_close_final(ni);
  } else if (v->vol) {
    rc = neg();
  }
  pthread_mutex_unlock(&v->lock);
  return rc;
}

typedef struct { char *name; uint64_t ref; int dir; } dent_t;
typedef struct { dent_t *e; size_t n, cap; int root; } dlist_t;

/* DOS 8.3 aliases, "." and "..", and the root's metadata files ($MFT...) are left out, as the old driver did. */
static int collect(void *ctx, const ntfschar *name, const int len, const int type, const s64 pos,
                   const MFT_REF mref, const unsigned dt) {
  dlist_t *l = ctx;
  (void)pos;
  uint64_t ref = MREF(mref);
  if (type == FILE_NAME_DOS || (l->root && ref < FILE_first_user)) return 0;
  char *s = NULL;
  if (ntfs_ucstombs(name, len, &s, 0) < 0) { errno = EILSEQ; return -1; } /* fail, so no copy skips it */
  if (!strcmp(s, ".") || !strcmp(s, "..")) { free(s); return 0; }
  if (l->n == l->cap) {
    size_t cap = l->cap ? l->cap * 2 : 64;
    dent_t *e = realloc(l->e, cap * sizeof *e);
    if (!e) { free(s); errno = ENOMEM; return -1; }
    l->e = e;
    l->cap = cap;
  }
  l->e[l->n++] = (dent_t){s, ref, dt == NTFS_DT_DIR};
  return 0;
}

int kntfs_readdir(kntfs_vol_t *v, uint64_t dir, kntfs_dir_cb cb, void *ctx) {
  dlist_t l = {0};
  l.root = dir == FILE_root;
  pthread_mutex_lock(&v->lock);
  int rc = -EIO;
  ntfs_inode *ni = v->vol ? ntfs_inode_open(v->vol, dir) : NULL;
  if (ni) {
    s64 pos = 0;
    if (!(ni->mrec->flags & MFT_RECORD_IS_DIRECTORY)) rc = -ENOTDIR;
    else rc = ntfs_readdir(ni, &pos, &l, collect) ? neg() : 0;
    ntfs_inode_close_final(ni);
  } else if (v->vol) {
    rc = neg();
  }
  for (size_t i = 0; !rc && i < l.n; i++) {
    kntfs_stat_t st;
    ntfs_inode *e = ntfs_inode_open(v->vol, l.e[i].ref);
    if (e) {
      fill(e, &st);
      ntfs_inode_close_final(e);
    } else {
      memset(&st, 0, sizeof st); /* unreadable record: listed by name only */
      st.inode = l.e[i].ref;
      st.is_dir = l.e[i].dir;
    }
    if (cb(ctx, l.e[i].name, &st)) break;
  }
  pthread_mutex_unlock(&v->lock);
  for (size_t i = 0; i < l.n; i++) free(l.e[i].name);
  free(l.e);
  return rc;
}

static void drop(kntfs_vol_t *v, kntfs_file_t *f) {
  for (kntfs_file_t **p = &v->open; *p; p = &(*p)->next)
    if (*p == f) { *p = f->next; break; }
}

static int busy(kntfs_vol_t *v, uint64_t inode) {
  for (kntfs_file_t *f = v->open; f; f = f->next)
    if (f->ni->mft_no == inode) return 1;
  return 0;
}

int kntfs_open(kntfs_vol_t *v, uint64_t inode, kntfs_file_t **out) {
  pthread_mutex_lock(&v->lock);
  int rc = -EIO;
  ntfs_inode *ni = v->vol ? ntfs_inode_open(v->vol, inode) : NULL;
  ntfs_attr *na = NULL;
  kntfs_file_t *f = NULL;
  if (!ni) {
    if (v->vol) rc = neg();
  } else if (ni->mrec->flags & MFT_RECORD_IS_DIRECTORY) {
    rc = -EISDIR;
  } else if (ni->flags & FILE_ATTR_REPARSE_POINT) {
    rc = -EOPNOTSUPP; /* WOF-compressed, deduped or a link: the plain data is not the content */
  } else if (!(na = ntfs_attr_open(ni, AT_DATA, AT_UNNAMED, 0))) {
    rc = neg();
  } else if (!(f = calloc(1, sizeof *f))) {
    rc = -ENOMEM;
  } else {
    *f = (kntfs_file_t){v, ni, na, (uint64_t)na->data_size, 0, v->open};
    v->open = f;
    *out = f;
    rc = 0;
  }
  if (rc) {
    if (na) ntfs_attr_close(na);
    if (ni) ntfs_inode_close_final(ni);
  }
  pthread_mutex_unlock(&v->lock);
  return rc;
}

ssize_t kntfs_pread(kntfs_file_t *f, void *buf, size_t len, uint64_t off) {
  pthread_mutex_lock(&f->v->lock);
  s64 n = ntfs_attr_pread(f->na, (s64)off, (s64)len, buf);
  ssize_t rc = n < 0 ? neg() : (ssize_t)n;
  pthread_mutex_unlock(&f->v->lock);
  return rc;
}

uint64_t kntfs_file_size(const kntfs_file_t *f) { return f->size; }

void kntfs_close(kntfs_file_t *f) {
  kntfs_vol_t *v = f->v;
  pthread_mutex_lock(&v->lock);
  ntfs_attr_close(f->na);
  ntfs_inode_close_final(f->ni);
  drop(v, f);
  settle(v);
  pthread_mutex_unlock(&v->lock);
  free(f);
}

/* ---- the write switch ---- */

int kntfs_can_write(kntfs_vol_t *v, char *why, size_t len) {
  pthread_mutex_lock(&v->lock);
  int rc = 0;
  if (!v->vol) { snprintf(why, len, "the drive could not be mounted again: replug it"); rc = -EIO; }
  else if (v->why[0]) { snprintf(why, len, "%s", v->why); rc = -EROFS; }
  pthread_mutex_unlock(&v->lock);
  return rc;
}

/* The read-only mount is swapped for a read-write one, only with no handle open. */
int kntfs_enable_write(kntfs_vol_t *v, char *err, size_t errlen) {
  pthread_mutex_lock(&v->lock);
  int rc = 0;
  if (!v->vol) { snprintf(err, errlen, "the drive could not be mounted again: replug it"); rc = -EIO; }
  else if (v->why[0]) { snprintf(err, errlen, "%s", v->why); rc = -EROFS; }
  else if (!NVolReadOnly(v->vol)) v->write_on = 1; /* still read-write: a switch-off waits for handles */
  else if (v->open) { snprintf(err, errlen, "files on it are open: try again when they are closed"); rc = -EBUSY; }
  else if ((rc = remount(v, NTFS_MNT_NONE))) snprintf(err, errlen, "ntfs-3g can't open it for writing: %s", strerror(-rc));
  else if (NVolReadOnly(v->vol)) { snprintf(err, errlen, "ntfs-3g mounted it read-only"); rc = -EROFS; }
  else v->write_on = 1;
  pthread_mutex_unlock(&v->lock);
  return rc;
}

int kntfs_is_writable(kntfs_vol_t *v) {
  pthread_mutex_lock(&v->lock);
  int on = writable(v);
  pthread_mutex_unlock(&v->lock);
  return on;
}

/* Writes refused from now on; synced, and read-only again once no handle is open. Returns the sync error. */
int kntfs_disable_write(kntfs_vol_t *v) {
  pthread_mutex_lock(&v->lock);
  v->write_on = 0;
  int rc = v->vol && !NVolReadOnly(v->vol) ? sync_vol(v->vol) : 0;
  if (!rc) settle(v); /* a failed flush keeps the mount, so a retry can still flush */
  pthread_mutex_unlock(&v->lock);
  return rc;
}

int kntfs_sync(kntfs_vol_t *v) {
  pthread_mutex_lock(&v->lock);
  int rc = v->vol && !NVolReadOnly(v->vol) ? sync_vol(v->vol) : 0;
  pthread_mutex_unlock(&v->lock);
  return rc;
}

/* ---- writing ---- */

/* A UTF-8 name to ntfs-3g's UTF-16; strict (a new name) refuses what Windows forbids. Returns the length. */
static int to_ucs(ntfs_volume *vol, const char *name, ntfschar **u, int strict) {
  *u = NULL;
  if (!*name || strchr(name, '/') || !strcmp(name, ".") || !strcmp(name, "..")) return -EINVAL;
  int len = ntfs_mbstoucs(name, u);
  if (len < 0) return neg();
  int rc = len > NTFS_MAX_NAME_LEN ? -ENAMETOOLONG : strict && ntfs_forbidden_names(vol, *u, len, TRUE) ? -EINVAL : len;
  if (rc < 0) { free(*u); *u = NULL; }
  return rc;
}

/* A folder to write in: the root or a user folder, never a metadata one ($Extend...). */
static ntfs_inode *open_dir(ntfs_volume *vol, uint64_t inode) {
  if (inode != FILE_root && inode < FILE_first_user) { errno = EPERM; return NULL; }
  ntfs_inode *ni = ntfs_inode_open(vol, inode);
  if (ni && !(ni->mrec->flags & MFT_RECORD_IS_DIRECTORY)) { ntfs_inode_close_final(ni); errno = ENOTDIR; return NULL; }
  return ni;
}

/* -EEXIST when the folder holds the name in any case (Windows compares names without case); a case-only
 * rename of old inside its own folder passes. */
static int name_free(ntfs_inode *dir, const ntfschar *u, int len, const ntfschar *old, int old_len) {
  ntfs_volume *vol = dir->vol;
  NVolClearCaseSensitive(vol);
  u64 ref = ntfs_inode_lookup_by_name(dir, u, len);
  NVolSetCaseSensitive(vol);
  if (ref == (u64)-1) return errno == ENOENT ? 0 : neg();
  if (old && ntfs_names_are_equal(old, old_len, u, len, IGNORE_CASE, vol->upcase, vol->upcase_len)) return 0;
  return -EEXIST;
}

/* The record number of name in an open folder. */
static int find(ntfs_inode *dir, const ntfschar *u, int len, uint64_t *inode) {
  u64 ref = ntfs_inode_lookup_by_name(dir, u, len);
  if (ref == (u64)-1) return neg();
  *inode = MREF(ref);
  return 0;
}

/* Drops one name of inode from a folder (ntfs_delete closes both inodes; it refuses a full folder). */
static int unlink_name(kntfs_vol_t *v, uint64_t parent, const ntfschar *u, int len, uint64_t inode) {
  ntfs_inode *dir = open_dir(v->vol, parent);
  if (!dir) return neg();
  ntfs_inode *ni = ntfs_inode_open(v->vol, inode);
  if (!ni) {
    int rc = neg();
    ntfs_inode_close_final(dir);
    return rc;
  }
  return ntfs_delete(v->vol, NULL, ni, dir, u, (u8)len) ? neg() : 0;
}

/* A new file or folder in parent; *ni is open on success. */
static int make(kntfs_vol_t *v, uint64_t parent, const char *name, mode_t type, ntfs_inode **ni) {
  ntfschar *u = NULL;
  ntfs_inode *dir = NULL;
  int len = to_ucs(v->vol, name, &u, 1), rc = len;
  if (len > 0 && !(dir = open_dir(v->vol, parent))) rc = neg();
  if (dir && !(rc = name_free(dir, u, len, NULL, 0)))
    rc = (*ni = ntfs_create(dir, const_cpu_to_le32(0), u, (u8)len, type)) ? 0 : neg();
  if (dir && ntfs_inode_close_final(dir) && !rc) { /* the new index entry may not be on disk */
    rc = neg();
    uint64_t ino = (*ni)->mft_no;
    ntfs_inode_close_final(*ni);
    *ni = NULL;
    unlink_name(v, parent, u, len, ino);
  }
  free(u);
  return rc;
}

/* mtime is not used: ntfs-3g stamps the current time. The file's space is reserved for size now. */
int kntfs_create(kntfs_vol_t *v, uint64_t parent, const char *name, uint64_t size, int64_t mtime, kntfs_file_t **out) {
  (void)mtime;
  ntfs_inode *ni = NULL;
  ntfs_attr *na = NULL;
  kntfs_file_t *f = NULL;
  pthread_mutex_lock(&v->lock);
  int rc = !writable(v) ? -EROFS : make(v, parent, name, S_IFREG, &ni);
  if (!rc && !(na = ntfs_attr_open(ni, AT_DATA, AT_UNNAMED, 0))) rc = neg();
  if (!rc && size && ntfs_attr_truncate_solid(na, (s64)size)) rc = neg(); /* ENOSPC here, not mid-copy */
  if (!rc && ntfs_inode_sync(ni)) rc = neg(); /* the record on disk now: an unplug mid-copy leaves no dangling entry */
  if (!rc && !(f = calloc(1, sizeof *f))) rc = -ENOMEM;
  if (!rc) {
    *f = (kntfs_file_t){v, ni, na, size, 0, v->open};
    v->open = f;
    *out = f;
  } else if (ni) {
    if (na) ntfs_attr_close(na);
    uint64_t ino = ni->mft_no;
    ntfs_inode_close_final(ni);
    ntfschar *u = NULL;
    int len = to_ucs(v->vol, name, &u, 0);
    if (len > 0) unlink_name(v, parent, u, len, ino); /* no half-made file left behind */
    free(u);
  }
  pthread_mutex_unlock(&v->lock);
  return rc;
}

int kntfs_wwrite(kntfs_file_t *f, const void *buf, size_t len) {
  pthread_mutex_lock(&f->v->lock);
  int rc = writable(f->v) ? 0 : -EROFS;
  const uint8_t *p = buf;
  while (!rc && len) {
    s64 n = ntfs_attr_pwrite(f->na, (s64)f->pos, (s64)len, p);
    if (n <= 0) { rc = n < 0 ? neg() : -EIO; break; }
    f->pos += (uint64_t)n;
    p += n;
    len -= (size_t)n;
  }
  pthread_mutex_unlock(&f->v->lock);
  return rc;
}

/* An unfinished file keeps only what was written (the caller removes it). */
int kntfs_wclose(kntfs_file_t *f) {
  kntfs_vol_t *v = f->v;
  pthread_mutex_lock(&v->lock);
  int rc = 0;
  if (f->pos < f->size && ntfs_attr_truncate(f->na, (s64)f->pos)) rc = neg();
  ntfs_inode_update_times(f->ni, NTFS_UPDATE_MCTIME);
  ntfs_attr_close(f->na);
  if (ntfs_inode_close_final(f->ni) && !rc) rc = neg();
  drop(v, f);
  settle(v);
  pthread_mutex_unlock(&v->lock);
  free(f);
  return rc;
}

int kntfs_mkdir(kntfs_vol_t *v, uint64_t parent, const char *name, int64_t mtime, uint64_t *inode) {
  (void)mtime;
  ntfs_inode *ni = NULL;
  pthread_mutex_lock(&v->lock);
  int rc = !writable(v) ? -EROFS : make(v, parent, name, S_IFDIR, &ni);
  if (!rc) {
    *inode = ni->mft_no;
    if (ntfs_inode_close_final(ni)) rc = neg();
  }
  pthread_mutex_unlock(&v->lock); /* done: ntfs.rs syncs next and logs a failed flush */
  return rc;
}

/* The record name names in parent, after the checks every write path shares. */
static int target(kntfs_vol_t *v, uint64_t parent, const ntfschar *u, int len, uint64_t *inode) {
  ntfs_inode *dir = open_dir(v->vol, parent);
  if (!dir) return neg();
  int rc = find(dir, u, len, inode);
  ntfs_inode_close_final(dir);
  if (!rc && *inode < FILE_first_user) rc = -EPERM;
  if (!rc && busy(v, *inode)) rc = -EBUSY;
  return rc;
}

int kntfs_unlink(kntfs_vol_t *v, uint64_t parent, const char *name) {
  ntfschar *u = NULL;
  uint64_t ino = 0;
  pthread_mutex_lock(&v->lock);
  int len = writable(v) ? to_ucs(v->vol, name, &u, 0) : -EROFS, rc = len < 0 ? len : 0;
  if (!rc) rc = target(v, parent, u, len, &ino);
  if (!rc) rc = unlink_name(v, parent, u, len, ino);
  pthread_mutex_unlock(&v->lock); /* done: ntfs.rs syncs next and logs a failed flush */
  free(u);
  return rc;
}

/* Moves from_parent/from_name to to_parent/to_name on this volume, files and folders alike. Never
 * replaces: -EEXIST when the new name exists. Link the new name, then unlink the old one, and unlink
 * the new one again when that fails (ntfs-3g's ntfs_fuse_safe_rename). ntfs.rs refuses moving a folder
 * into itself; only the direct case is checked here. */
int kntfs_rename(kntfs_vol_t *v, uint64_t from_parent, const char *from_name, uint64_t to_parent, const char *to_name) {
  ntfschar *fu = NULL, *tu = NULL;
  ntfs_inode *dir = NULL, *ni = NULL;
  uint64_t ino = 0;
  pthread_mutex_lock(&v->lock);
  int fl = writable(v) ? to_ucs(v->vol, from_name, &fu, 0) : -EROFS;
  /* ponytail: strict even when vswap renames back to a name Windows forbids (aux.txt...); that fails and the old
   * file stays under its aside name, nothing is lost. A non-strict flag if users hit it. */
  int tl = fl < 0 ? fl : to_ucs(v->vol, to_name, &tu, 1);
  int rc = tl < 0 ? tl : 0;
  if (!rc && from_parent == to_parent && !strcmp(from_name, to_name)) goto out;
  if (!rc) rc = target(v, from_parent, fu, fl, &ino);
  if (!rc && ino == to_parent) rc = -EINVAL;
  if (!rc && !(dir = open_dir(v->vol, to_parent))) rc = neg();
  if (!rc && !(ni = ntfs_inode_open(v->vol, ino))) rc = neg();
  if (!rc) rc = name_free(dir, tu, tl, from_parent == to_parent ? fu : NULL, fl);
  if (!rc && ntfs_link(ni, dir, tu, (u8)tl)) rc = neg();
  int linked = !rc;
  /* The folder first, then the inode (ntfs_fuse_link); a failed close keeps the source name. */
  if (dir && ntfs_inode_close_final(dir) && !rc) rc = neg();
  if (ni && ntfs_inode_close_final(ni) && !rc) rc = neg();
  if (rc) {
    int e = rc;
    if (linked) unlink_name(v, to_parent, tu, tl, ino); /* best effort */
    rc = e;
    goto out;
  }
  rc = unlink_name(v, from_parent, fu, fl, ino);
  if (rc) unlink_name(v, to_parent, tu, tl, ino);
out:
  pthread_mutex_unlock(&v->lock);
  free(fu);
  free(tu);
  return rc;
}
