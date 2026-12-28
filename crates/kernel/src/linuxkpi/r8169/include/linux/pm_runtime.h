#ifndef _DRAGOS_R8169_PM_RUNTIME_H
#define _DRAGOS_R8169_PM_RUNTIME_H
#include <linux/types.h>
struct device;
void pm_runtime_enable(struct device *d);
void pm_runtime_disable(struct device *d);
void pm_runtime_get_noresume(struct device *d);
void pm_runtime_put_noidle(struct device *d);
int pm_runtime_get_sync(struct device *d);
int pm_runtime_put_sync(struct device *d);
void pm_runtime_mark_last_busy(struct device *d);
void pm_runtime_put_autosuspend(struct device *d);
void pm_runtime_set_autosuspend_delay(struct device *d, int ms);
void pm_runtime_use_autosuspend(struct device *d);
void pm_runtime_dont_use_autosuspend(struct device *d);
int pm_runtime_resume_and_get(struct device *d);
void pm_runtime_put_sync_suspend(struct device *d);
void pm_runtime_forbid(struct device *d);
void pm_runtime_allow(struct device *d);
int pm_request_resume(struct device *d);
int pm_runtime_idle(struct device *d);
bool pm_runtime_active(struct device *d);
int pm_schedule_suspend(struct device *d, unsigned int delay);
#endif
