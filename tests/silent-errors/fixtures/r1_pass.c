/* R1 sites that are all reported. */
#include <linux/completion.h>

static int wait_reported(struct completion *c, wait_queue_head_t *wq, bool cond)
{
	unsigned long left;
	int err = 0;

	left = wait_for_completion_timeout(c,
					   msecs_to_jiffies(5000));
	if (left == 0) {
		pr_warn("demo: completion timed out\n");
		return -ETIMEDOUT;
	}
	if (!wait_event_timeout(*wq, cond, 10))
		return NV_RS_FAIL(demo, -ETIMEDOUT, "event wait expired");
	if (NV_RS_WAIT_TIMEOUT(demo, !wait_event_timeout(*wq, cond, 10), 10, "wrapped"))
		return -EIO;
	if (err)
		return kms_fail(-ETIMEDOUT, "alias");
	while (!wait_event_timeout(*wq, cond, HZ))
		dev_warn(NULL, "still waiting\n");
	if (cond) {
		nv_rs_trace_fail(demo, -ETIMEDOUT, "traced");
		err = -ETIMEDOUT;
	}
	/* return -ETIMEDOUT; is only a comment */
	pr_info("return -ETIMEDOUT in a string\n");
	if (err == -ETIMEDOUT || err != -ETIMEDOUT)
		err = 0;
	schedule_timeout(1);
	return err;
}

static int poll_success_first(void __iomem *reg)
{
	u32 v;
	int ret;

	ret = read_poll_timeout(readl, v, v & 1, 10, 1000, false, reg);
	if (!ret)
		return 0;
	return NV_RS_FAIL(demo, ret, "bit 0 never set");
}

#if defined(A)
static int conditional(void) {
#else
static int conditional(int x) {
#endif
	return 0;
}

/* Past an unconditional write the variable no longer holds the wait result. */
static int reassigned(wait_queue_head_t *wq, bool cond, bool cancel)
{
	long ret;

	ret = wait_event_timeout(*wq, cond, HZ);
	if (cancel) {
		ret = 0;
		if (!ret)
			return -EINTR;
	}
	ret = 0;
	if (!ret)
		return -EIO;
	return 0;
}
