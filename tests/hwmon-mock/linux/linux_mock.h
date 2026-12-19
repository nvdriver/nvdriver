#ifndef HWMOON_LINUX_MOCK_H
#define HWMOON_LINUX_MOCK_H

#include <assert.h>
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;
typedef unsigned short umode_t;

#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_rmb() do { } while (0)
#define smp_wmb() do { } while (0)

#ifndef CONFIG_HWMON
#define CONFIG_HWMON 1
#endif
#define IS_ENABLED(config) (config)

#define HZ 1000
static unsigned long mock_jiffies;
#define jiffies mock_jiffies
#define msecs_to_jiffies(ms) ((unsigned long)(ms) * HZ / 1000)
#define time_before(a, b) ((long)(b) - (long)(a) > 0)
#define time_after(a, b) time_before(b, a)

typedef struct { int counter; } atomic_t;
typedef struct { long long counter; } atomic64_t;
#define atomic_read(v) ((v)->counter)
#define atomic_set(v, i) ((v)->counter = (i))
#define atomic_or(i, v) ((v)->counter |= (i))
#define atomic_andnot(i, v) ((v)->counter &= ~(i))
#define atomic64_read(v) ((v)->counter)
#define atomic64_set(v, i) ((v)->counter = (i))

struct mutex { int locked; };
#define DEFINE_MUTEX(name) struct mutex name = { .locked = 0 }
#define mutex_init(m) do { (m)->locked = 0; } while (0)
#define mutex_lock(m) do { assert(!(m)->locked); (m)->locked = 1; } while (0)
#define mutex_unlock(m) do { assert((m)->locked); (m)->locked = 0; } while (0)
static inline int mutex_trylock(struct mutex *m)
{
    if (m->locked)
        return 0;
    m->locked = 1;
    return 1;
}

typedef struct { int locked; } spinlock_t;
#define DEFINE_SPINLOCK(name) spinlock_t name = { 0 }
#define spin_lock_init(l) do { (l)->locked = 0; } while (0)
#define spin_lock_irqsave(l, f) do { assert(!(l)->locked); (l)->locked = 1; (void)(f); } while (0)
#define spin_unlock_irqrestore(l, f) do { assert((l)->locked); (l)->locked = 0; (void)(f); } while (0)

#ifndef container_of
#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))
#endif

struct work_struct {
    void (*func)(struct work_struct *);
    int pending;
};

#define DECLARE_WORK(name, fn) struct work_struct name = { .func = (fn), .pending = 0 }

static inline bool queue_work(void *wq, struct work_struct *w)
{
    (void)wq;
    if (w->pending)
        return false;
    w->pending = 1;
    return true;
}

static inline bool cancel_work_sync(struct work_struct *w)
{
    bool was = w->pending != 0;
    w->pending = 0;
    return was;
}

struct delayed_work {
    struct work_struct work;
    int pending;
    unsigned long due_jiffies;
};

static inline struct delayed_work *to_delayed_work(struct work_struct *w)
{
    return container_of(w, struct delayed_work, work);
}

#define DECLARE_DELAYED_WORK(name, fn) \
    struct delayed_work name = { .work = { .func = (fn), .pending = 0 }, .pending = 0, .due_jiffies = 0 }

#define INIT_DELAYED_WORK(dw, fn) do { \
    (dw)->work.func = (fn); \
    (dw)->pending = 0; \
    (dw)->due_jiffies = 0; \
} while (0)

#define system_wq ((void *)0)
#define system_percpu_wq ((void *)0)
#define system_unbound_wq ((void *)0)
#define system_dfl_wq ((void *)0)

static inline bool queue_delayed_work(void *wq, struct delayed_work *dw, unsigned long delay)
{
    (void)wq;
    if (dw->pending)
        return false;
    dw->pending = 1;
    dw->due_jiffies = mock_jiffies + delay;
    return true;
}

static inline bool mod_delayed_work(void *wq, struct delayed_work *dw, unsigned long delay)
{
    (void)wq;
    dw->pending = 1;
    dw->due_jiffies = mock_jiffies + delay;
    return true;
}

static inline bool cancel_delayed_work_sync(struct delayed_work *dw)
{
    bool was = dw->pending != 0;
    dw->pending = 0;
    return was;
}

#include <errno.h>
#include <stdlib.h>

struct kernel_param { void *arg; };
struct kernel_param_ops {
    int (*set)(const char *val, const struct kernel_param *kp);
    int (*get)(char *buf, const struct kernel_param *kp);
};
static inline int kstrtouint(const char *s, unsigned int base, unsigned int *res)
{
    char *end = NULL;
    unsigned long v;
    if (!s || !*s)
        return -EINVAL;
    v = strtoul(s, &end, (int)base);
    if (!end || (*end != '\0' && *end != '\n'))
        return -EINVAL;
    *res = (unsigned int)v;
    return 0;
}
static inline int param_get_uint(char *buf, const struct kernel_param *kp)
{
    return snprintf(buf, 32, "%u\n", *(unsigned int *)kp->arg);
}
#define module_param(name, type, perm) \
    static inline void mock_set_##name(unsigned int v) { name = v; }
#define module_param_cb(name, ops, parg, perm) \
    static inline void mock_set_##name(unsigned int v) { \
        char _b[32]; struct kernel_param _kp = { .arg = (parg) }; \
        snprintf(_b, sizeof(_b), "%u", v); \
        (void)(ops)->set(_b, &_kp); \
    }
#define MODULE_PARM_DESC(name, desc)
static unsigned int mock_pin_guard_warns __attribute__((unused));

struct pci_dev;

struct device { void *driver_data; int is_pci; struct pci_dev *pci; };
#define dev_get_drvdata(d) ((d)->driver_data)
#define dev_set_drvdata(d, p) ((d)->driver_data = (p))
#define dev_is_pci(d) ((d)->is_pci)
static inline struct pci_dev *to_pci_dev(struct device *d) { return d->pci; }
#define PCI_VENDOR_ID_NVIDIA 0x10de

struct attribute { const char *name; unsigned short mode; };
struct attribute_group { const char *name; struct attribute **attrs; };
struct device_attribute {
    struct attribute attr;
    ssize_t (*show)(struct device *dev, struct device_attribute *attr, char *buf);
};
#define __stringify(x) #x
#define __ATTR_RO(_name) { .attr = { .name = __stringify(_name), .mode = 0444 }, .show = _name##_show }
#define DEVICE_ATTR_RO(_name) struct device_attribute dev_attr_##_name = __ATTR_RO(_name)
#define ATTRIBUTE_GROUPS(_name) \
    static const struct attribute_group _name##_group = { .attrs = _name##_attrs }; \
    static const struct attribute_group *const _name##_groups[] = { &_name##_group, NULL }

static int mock_pr_warn_calls __attribute__((unused));
#define pr_warn(fmt, ...) \
    do { mock_pr_warn_calls++; if (0) printf((fmt), ##__VA_ARGS__); } while (0)
#define pr_warn_ratelimited(fmt, ...) \
    do { mock_pr_warn_calls++; mock_pin_guard_warns++; if (0) printf((fmt), ##__VA_ARGS__); } while (0)

#define sysfs_emit(buf, fmt, ...) snprintf(buf, 4096, fmt, __VA_ARGS__)

enum hwmon_sensor_types {
    hwmon_temp, hwmon_in, hwmon_curr, hwmon_power, hwmon_energy,
    hwmon_humidity, hwmon_fan, hwmon_pwm, hwmon_intrusion, hwmon_max,
};
#define hwmon_temp_input 1
#define hwmon_temp_max 2
#define hwmon_temp_crit 3
#define hwmon_temp_label 4
#define hwmon_power_average 1
#define hwmon_power_cap 2
#define hwmon_in_input 1
#define hwmon_in_label 2
#define hwmon_curr_input 1
#define hwmon_curr_crit 2
#define hwmon_curr_label 3
#define BIT(x) (1UL << (x))
#define HWMON_T_INPUT BIT(0)
#define HWMON_T_MAX BIT(1)
#define HWMON_T_CRIT BIT(2)
/* Mirrors the kernel derivation: the label config bit is the label
 * attribute's bit position. */
#define HWMON_T_LABEL BIT(hwmon_temp_label)
#define HWMON_P_AVERAGE BIT(0)
#define HWMON_P_CAP BIT(1)
#define HWMON_I_INPUT BIT(0)
#define HWMON_I_LABEL BIT(hwmon_in_label)
#define HWMON_C_INPUT BIT(0)
#define HWMON_C_CRIT BIT(1)
#define HWMON_C_LABEL BIT(hwmon_curr_label)
struct hwmon_channel_info { enum hwmon_sensor_types type; const u32 *config; };
#define HWMON_CHANNEL_INFO(stype, ...) \
    &(struct hwmon_channel_info){ .type = hwmon_##stype, .config = (u32[]){ __VA_ARGS__ } }
struct hwmon_ops {
    umode_t (*is_visible)(const void *drvdata, enum hwmon_sensor_types type, u32 attr, int channel);
    int (*read)(struct device *dev, enum hwmon_sensor_types type, u32 attr, int channel, long *val);
    int (*read_string)(struct device *dev, enum hwmon_sensor_types type, u32 attr, int channel,
                       const char **str);
};
struct hwmon_chip_info { const struct hwmon_ops *ops; const struct hwmon_channel_info *const *info; };

struct hwmon_device_mock { int registered; };
struct device *hwmon_device_register_with_info(struct device *dev, const char *name,
        const void *drvdata, const struct hwmon_chip_info *chip,
        const struct attribute_group *const *groups);
void hwmon_device_unregister(struct device *hwmon);

#define IS_ERR(p) ((long)(p) < 0 && (long)(p) > -4095)
#define PTR_ERR(p) ((int)(long)(p))

struct pci_bus { unsigned char number; };
struct pci_dev {
    struct pci_bus *bus;
    unsigned int devfn;
    unsigned short vendor;
    unsigned short device;
    struct device dev;
};
static inline int pci_domain_nr(struct pci_bus *bus) { (void)bus; return 0; }
#define PCI_SLOT(devfn) (((devfn) >> 3) & 0x1f)

#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))

/* errno values used by hwmon_adapter.c (kernel headers provide these
 * transitively; the mock supplies them directly). */
#define EINVAL 22
#define ENODATA 61
#define ENOSPC 28
#define EEXIST 17
#define EOPNOTSUPP 95
#define ENODEV 19

#endif
