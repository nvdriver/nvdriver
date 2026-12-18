/* Every line marked with an expectation comment is a silent timeout. */
static int wait_silent(struct completion *c, wait_queue_head_t *wq, bool cond)
{
	unsigned long left;
	int rc = 0;

	pr_warn("demo: an unrelated report earlier in the block\n");
	left = wait_for_completion_timeout(c, msecs_to_jiffies(5000));
	if (left == 0) /* expect R1 */
		return -ETIMEDOUT;
	if (cond)
		return -ETIMEDOUT; /* expect R1 */
	while (!wait_event_timeout(*wq, /* expect R1 */
				   cond, HZ)) {
		cpu_relax();
	}
	if (cond) {
		if (rc) {
			pr_err("a report in a nested block does not count\n");
		}
		rc = -ETIMEDOUT; /* expect R1 */
		goto out;
	}
	if (cond) {
		if (rc)
			pr_err("a report in a braceless child does not count either\n");
		rc = -ETIMEDOUT; /* expect R1 */
		goto out;
	}
	left = wait_event_interruptible_timeout(*wq, cond, HZ);
	if (left <= 0) /* expect R1 */
		return -EINTR;
	left = wait_event_interruptible_timeout(*wq, cond, HZ);
	if ((long)left < 0)
		return -EINTR;
	if (!left) /* expect R1 */
		return -EIO;
out:
	return rc;
}

static int poll_silent(void __iomem *reg)
{
	u32 v;
	int ret;

	ret = readx_poll_timeout(readl, reg, v, v & 1, 10, 1000);
	if (ret == -ETIMEDOUT) /* expect R1 */
		return -EIO;
	ret = read_poll_timeout(readl, v, v & 1, 10, 1000, false, reg);
	if (ret) /* expect R1 */
		return ret;
	return 0;
}

static int alternate_branch(void)
{
#ifdef NV_RS_HOST_FIXTURE
	return 0;
#else
	return -ETIMEDOUT; /* expect R1 */
#endif
}

struct demo_state {
	long ret;
};

/* Writes that leave the wait result in place on some path keep it tracked. */
static int still_tracked(wait_queue_head_t *wq, struct demo_state *state, bool cond, bool cancel)
{
	long ret;

	ret = wait_event_timeout(*wq, cond, HZ);
	state->ret = 0;
	if (!ret) /* expect R1 */
		return -EIO;
	ret = wait_event_timeout(*wq, cond, HZ);
	if (cancel) {
		ret = -EINTR;
		return ret;
	}
	if (cancel)
		ret = 1;
	if (!ret) /* expect R1 */
		return -EIO;
	ret = wait_event_timeout(*wq, cond, HZ);
	if (cancel) {
		long ret = 1;

		if (!ret)
			return -EINVAL;
	}
	if (!ret) /* expect R1 */
		return -EIO;
	return 0;
}
