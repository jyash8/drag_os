/* Clean-room DragOS LinuxKPI header: drm/gpu_scheduler.h */
#ifndef _DRAGOS_DRM_GPU_SCHEDULER_H
#define _DRAGOS_DRM_GPU_SCHEDULER_H

#include <linux/kref.h>
#include <linux/types.h>

enum drm_sched_priority {
    DRM_SCHED_PRIORITY_KERNEL = 0,
    DRM_SCHED_PRIORITY_HIGH   = 1,
    DRM_SCHED_PRIORITY_NORMAL = 2,
    DRM_SCHED_PRIORITY_LOW    = 3,
    DRM_SCHED_PRIORITY_COUNT  = 4,
};

enum drm_gpu_sched_stat {
    DRM_GPU_SCHED_STAT_NONE    = 0,
    DRM_GPU_SCHED_STAT_NOMINAL = 1,
    DRM_GPU_SCHED_STAT_ENODEV  = 2,
};

struct drm_gpu_scheduler;
struct drm_sched_entity;
struct drm_sched_entity_queue;
struct drm_sched_state;

struct drm_sched_fence {
    struct kref refcount;
    u32 _pad0;
    u64 seqno;
    u64 context;
    bool scheduled;
    bool signaled;
    u8 _pad1[2];
    int error;
};

struct drm_sched_job {
    struct drm_gpu_scheduler *sched;
    struct drm_sched_entity *entity;
    struct drm_sched_fence *s_fence;
    u64 id;
    u32 credits;
    bool enqueued;
    u8 _pad[3];
};

struct drm_sched_backend_ops {
    struct drm_sched_fence *(*run_job)(struct drm_sched_job *sched_job);
    enum drm_gpu_sched_stat (*timedout_job)(struct drm_sched_job *sched_job);
    void (*free_job)(struct drm_sched_job *sched_job);
};

struct drm_sched_entity {
    u32 priority;
    bool stopped;
    u8 _pad[3];
    void *last_user;
    struct drm_gpu_scheduler *rq_sched;
    struct drm_sched_entity_queue *queue;
};

struct drm_gpu_scheduler {
    const struct drm_sched_backend_ops *ops;
    u32 credit_limit;
    bool ready;
    u8 _pad[3];
    u64 next_seqno;
    u64 context_id;
    long timeout;
    const char *name;
    void *dev;
    struct drm_sched_state *state;
};

_Static_assert(sizeof(struct drm_sched_fence) == 32, "drm_sched_fence size mismatch");
_Static_assert(sizeof(struct drm_sched_job) == 40, "drm_sched_job size mismatch");
_Static_assert(sizeof(struct drm_sched_backend_ops) == 24, "drm_sched_backend_ops size mismatch");
_Static_assert(sizeof(struct drm_sched_entity) == 32, "drm_sched_entity size mismatch");
_Static_assert(sizeof(struct drm_gpu_scheduler) == 64, "drm_gpu_scheduler size mismatch");

struct drm_sched_fence *drm_sched_fence_get(struct drm_sched_fence *fence);
void drm_sched_fence_put(struct drm_sched_fence *fence);
bool drm_sched_fence_is_signaled(const struct drm_sched_fence *fence);
void drm_sched_fence_signal(struct drm_sched_fence *fence, int error);

int drm_sched_init(struct drm_gpu_scheduler *sched,
                   const struct drm_sched_backend_ops *ops,
                   u32 num_rqs,
                   u32 credit_limit,
                   u32 hang_limit,
                   long timeout,
                   void *score,
                   const char *name,
                   void *dev);
void drm_sched_fini(struct drm_gpu_scheduler *sched);

int drm_sched_entity_init(struct drm_sched_entity *entity,
                          u32 priority,
                          struct drm_gpu_scheduler **sched_list,
                          u32 num_sched_list,
                          int *guilty);
void drm_sched_entity_destroy(struct drm_sched_entity *entity);
void drm_sched_entity_push_job(struct drm_sched_job *job);

int drm_sched_job_init(struct drm_sched_job *job,
                       struct drm_sched_entity *entity,
                       u32 credits,
                       void *owner);
void drm_sched_job_arm(struct drm_sched_job *job);
void drm_sched_job_cleanup(struct drm_sched_job *job);
void drm_sched_process_job(struct drm_gpu_scheduler *sched, struct drm_sched_job *job);
enum drm_gpu_sched_stat drm_sched_check_timeout(struct drm_gpu_scheduler *sched);

#endif /* _DRAGOS_DRM_GPU_SCHEDULER_H */
