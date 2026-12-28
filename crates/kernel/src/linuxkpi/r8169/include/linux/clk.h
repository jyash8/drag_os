#ifndef _DRAGOS_R8169_CLK_H
#define _DRAGOS_R8169_CLK_H
struct clk;
struct device;
static inline struct clk *devm_clk_get_optional_enabled(struct device *d, const char *id) { (void)d; (void)id; return NULL; }
static inline int clk_prepare_enable(struct clk *c) { (void)c; return 0; }
static inline void clk_disable_unprepare(struct clk *c) { (void)c; }
#endif
