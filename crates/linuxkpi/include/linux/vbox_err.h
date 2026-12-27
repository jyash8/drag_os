#ifndef _DRAGOS_LINUX_VBOX_ERR_H
#define _DRAGOS_LINUX_VBOX_ERR_H
#define VINF_SUCCESS             0
#define VERR_INVALID_PARAMETER  (-2)
#define VERR_INVALID_POINTER    (-6)
#define VERR_NO_MEMORY          (-8)
#define VERR_NOT_IMPLEMENTED    (-12)
#define VERR_BUFFER_OVERFLOW    (-37)
#define VERR_NOT_SUPPORTED      (-37)
#define VERR_INVALID_FUNCTION   (-36)
#define VERR_TOO_MUCH_DATA      (-39)
#define VINF_HGSMI_NO_RESPONSE  1
#define RT_SUCCESS(rc)          ((rc) >= 0)
#define RT_FAILURE(rc)          ((rc) < 0)
#endif
