// Single-directory macOS control for consumers that actually need size and mtime.
#include <dirent.h>
#include <errno.h>
#include <stddef.h>
#include <err.h>
#include <fcntl.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/attr.h>
#include <sys/stat.h>
#include <sys/vnode.h>
#include <time.h>
#include <unistd.h>

// Count and fingerprint each regular file independently of enumeration order.
struct totals {
    uint64_t files, bytes, digest;
};

static void record(struct totals *out, const char *name, off_t size, struct timespec mtime) {
    uint64_t hash = UINT64_C(14695981039346656037);
    for (const unsigned char *p = (const unsigned char *)name; *p; ++p)
        hash = (hash ^ *p) * UINT64_C(1099511628211);
    hash = (hash ^ (uint64_t)size) * UINT64_C(1099511628211);
    hash = (hash ^ (uint64_t)mtime.tv_sec) * UINT64_C(1099511628211);
    out->digest ^= hash ^ (uint64_t)mtime.tv_nsec;
    out->bytes += size;
    ++out->files;
}

static struct totals per_entry(const char *path) {
    struct totals out = {0};
    DIR *dir = opendir(path);
    if (!dir) err(1, "opendir");
    for (;;) {
        errno = 0;
        struct dirent *entry = readdir(dir);
        if (!entry) {
            if (errno) err(1, "readdir");
            break;
        }
        if (entry->d_name[0] == '.') continue;
        struct stat st;
        if (fstatat(dirfd(dir), entry->d_name, &st, AT_SYMLINK_NOFOLLOW)) err(1, "fstatat");
        if (S_ISREG(st.st_mode)) record(&out, entry->d_name, st.st_size, st.st_mtimespec);
    }
    closedir(dir);
    return out;
}

// Darwin packs filesystem attributes on 4-byte boundaries, including off_t and timespec.
#pragma pack(push, 4)
struct attributes {
    uint32_t length;
    attribute_set_t returned;
    attrreference_t name;
    fsobj_type_t type;
    struct timespec mtime;
    off_t size;
};
#pragma pack(pop)

static struct totals bulk(const char *path) {
    struct totals out = {0};
    struct attrlist attrs = {
        .bitmapcount = ATTR_BIT_MAP_COUNT,
        .commonattr = ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_NAME | ATTR_CMN_OBJTYPE | ATTR_CMN_MODTIME,
        .fileattr = ATTR_FILE_DATALENGTH
    };
    int fd = open(path, O_RDONLY | O_DIRECTORY);
    if (fd < 0) err(1, "open");
    _Alignas(8) unsigned char buffer[64 * 1024];
    int count;
    while ((count = getattrlistbulk(fd, &attrs, buffer, sizeof(buffer), FSOPT_PACK_INVAL_ATTRS)) > 0) {
        size_t pos = 0;
        for (int i = 0; i < count; ++i) {
            struct attributes item;
            if (sizeof(item) > sizeof(buffer) - pos) errx(1, "short header");
            memcpy(&item, buffer + pos, sizeof(item));
            if (item.length < sizeof(item) || item.length > sizeof(buffer) - pos) errx(1, "bad length");
            if ((item.returned.commonattr & attrs.commonattr) != attrs.commonattr) errx(1, "missing common attrs");
            if (item.type == VREG) {
                if (!(item.returned.fileattr & ATTR_FILE_DATALENGTH)) errx(1, "missing size");
                if (item.name.attr_dataoffset < 0) errx(1, "bad name reference");
                size_t start = offsetof(struct attributes, name) + (size_t)item.name.attr_dataoffset;
                size_t len = item.name.attr_length;
                if (start < sizeof(item) || start >= item.length || !len || len > item.length - start)
                    errx(1, "bad name length");
                const char *name = (const char *)(buffer + pos + start);
                if (name[len - 1] != '\0') errx(1, "bad filename");
                if (name[0] != '.') record(&out, name, item.size, item.mtime);
            }
            pos += item.length;
        }
    }
    if (count < 0) err(1, "getattrlistbulk");
    close(fd);
    return out;
}

int main(int argc, char **argv) {
    if (argc != 3 || (strcmp(argv[1], "bulk") && strcmp(argv[1], "stat")))
        errx(1, "usage: profile_attributes bulk|stat directory");
    uint64_t start = clock_gettime_nsec_np(CLOCK_MONOTONIC);
    struct totals out = !strcmp(argv[1], "bulk") ? bulk(argv[2]) : per_entry(argv[2]);
    uint64_t elapsed = clock_gettime_nsec_np(CLOCK_MONOTONIC) - start;
    printf("%" PRIu64 ",%" PRIu64 ",%" PRIu64 ",%" PRIu64 "\n", elapsed, out.files, out.bytes, out.digest);
    return 0;
}
