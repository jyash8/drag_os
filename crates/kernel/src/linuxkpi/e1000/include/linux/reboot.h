/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 */
#ifndef _DRAGOS_KPI_LINUX_REBOOT_H_
#define _DRAGOS_KPI_LINUX_REBOOT_H_

/* System power state the driver's shutdown path queries (public enum). */
enum system_states {
	SYSTEM_BOOTING,
	SYSTEM_RUNNING,
	SYSTEM_HALT,
	SYSTEM_POWER_OFF,
	SYSTEM_RESTART,
	SYSTEM_SUSPEND,
};

extern enum system_states system_state;

void kernel_restart(char *cmd);
void kernel_power_off(void);
void kernel_halt(void);

#endif /* _DRAGOS_KPI_LINUX_REBOOT_H_ */
