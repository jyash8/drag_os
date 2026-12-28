#ifndef _DRAGOS_R8169_PM_RUNTIME_H
#define _DRAGOS_R8169_PM_RUNTIME_H
struct device;
static inline void pm_runtime_enable(struct device *d) { (void)d; }
static inline void pm_runtime_disable(struct device *d) { (void)d; }
static inline void pm_runtime_get_noresume(struct device *d) { (void)d; }
static inline void pm_runtime_put_noidle(struct device *d) { (void)d; }
static inline int pm_runtime_get_sync(struct device *d) { (void)d; return 0; }
static inline int pm_runtime_put_sync(struct device *d) { (void)d; return 0; }
static inline void pm_runtime_mark_last_busy(struct device *d) { (void)d; }
static inline void pm_runtime_put_autosuspend(struct device *d) { (void)d; }
static inline void pm_runtime_set_autosuspend_delay(struct device *d, int ms) { (void)d; (void)ms; }
static inline void pm_runtime_use_autosuspend(struct device *d) { (void)d; }
static inline void pm_runtime_dont_use_autosuspend(struct device *d) { (void)d; }
static inline int pm_runtime_resume_and_get(struct device *d) { (void)d; return 0; }
static inline void pm_runtime_put_sync_suspend(struct device *d) { (void)d; }
static inline void pm_runtime_forbid(struct device *d) { (void)d; }
static inline void pm_runtime_allow(struct device *d) { (void)d; }
static inline int pm_request_resume(struct device *d) { (void)d; return 0; }
static inline int pm_runtime_idle(struct device *d) { (void)d; return 0; }
static inline bool pm_runtime_active(struct device *d) { (void)d; return true; }
static inline int pm_schedule_suspend(struct device *d, unsigned int delay) { (void)d; (void)delay; return 0; }
#endif
