// Benchmark-only shim for liburing's inline SQE and CQE helpers.
#include <errno.h>
#include <fcntl.h>
#include <liburing.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int obj_ring_create(unsigned depth, struct io_uring **out) {
    struct io_uring *ring = malloc(sizeof(*ring));
    if (!ring)
        return -ENOMEM;
    int err = io_uring_queue_init(depth, ring,
            IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN);
    if (err < 0) {
        free(ring);
        return err;
    }
    *out = ring;
    return 0;
}

void obj_ring_destroy(struct io_uring *ring) {
    io_uring_queue_exit(ring);
    free(ring);
}

// The calling thread owns this ring. Each call starts and ends with both queues empty.
// A failed open becomes a negative errno at its own position. A ring transport failure
// invalidates the benchmark process; exit before releasing any in-flight path storage.
void obj_open_batch(struct io_uring *ring, const char *paths, const size_t *offsets,
                    unsigned count, int *results) {
    for (unsigned i = 0; i < count; ++i) {
        struct io_uring_sqe *sqe = io_uring_get_sqe(ring);
        if (!sqe)
            abort();
        io_uring_prep_openat(sqe, AT_FDCWD, paths + offsets[i], O_RDONLY | O_CLOEXEC, 0);
#if OBJ_FORCE_ASYNC
        // Separate control: request kernel worker dispatch for every open.
        sqe->flags |= IOSQE_ASYNC;
#endif
        io_uring_sqe_set_data64(sqe, i);
    }
    while (io_uring_cq_ready(ring) < count) {
        int rc = io_uring_submit_and_wait(ring, count);
        if (rc < 0 && rc != -EINTR) {
            fprintf(stderr, "open-batch submission failed: %s\n", strerror(-rc));
            abort();
        }
    }
    unsigned head;
    struct io_uring_cqe *cqe;
    io_uring_for_each_cqe(ring, head, cqe) {
        if (cqe->user_data >= count)
            abort();
        results[cqe->user_data] = cqe->res;
    }
    io_uring_cq_advance(ring, count);
}
