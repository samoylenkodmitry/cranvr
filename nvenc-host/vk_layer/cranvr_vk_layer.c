/*
 * Vulkan implicit layer exporting tagged DXVK/Vulkan stereo VR swapchain images
 * (`cranvr_stereo_slot_<0..7>`) zero-copy to `cranvr-nvenc-host`'s SlotReceiver
 * over UNIX socket `SCM_RIGHTS` (`CRANVR_SLOT_SOCKET`).
 *
 * When `CRANVR_SLOT_SOCKET` is unset or empty, the layer is a transparent pass-through
 * with zero socket I/O and zero overhead on unrelated Vulkan applications.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
#include <vulkan/vk_layer.h>

#define CRANVR_SLOT_MAGIC       0x4356534Cu
#define CRANVR_SLOT_VERSION     1u
#define CRANVR_SLOT_MSG_LEN     32u
#define CRANVR_SLOT_OP_REGISTER 1u
#define CRANVR_SLOT_OP_UNREG    2u
#define CRANVR_SLOT_STATUS_OK   0u
#define CRANVR_MAX_SLOTS        8u

#define CRANVR_TAG_PREFIX "cranvr_stereo_slot_"

struct tracked_mem {
    VkDeviceMemory mem;
    uint64_t size;
    VkExternalMemoryHandleTypeFlags export_types;
    int32_t registered_slot;
    struct tracked_mem *next;
};

struct tracked_img {
    VkImage img;
    VkImageTiling tiling;
    VkExternalMemoryHandleTypeFlags export_types;
    VkDeviceMemory bound_mem;
    uint64_t bind_offset;
    bool bound;
    int32_t pending_slot;
    int32_t registered_slot;
    struct tracked_img *next;
};

struct inst_dispatch {
    void *key;
    VkInstance instance;
    bool debug_utils_enabled;
    PFN_vkGetInstanceProcAddr gipa;
    PFN_vkDestroyInstance destroy_instance;
    PFN_vkSetDebugUtilsObjectNameEXT set_debug_name;
    struct inst_dispatch *next;
};

struct dev_dispatch {
    void *key;
    VkDevice dev;
    struct inst_dispatch *inst;
    PFN_vkGetDeviceProcAddr gdpa;
    PFN_vkDestroyDevice destroy_device;
    PFN_vkCreateImage create_image;
    PFN_vkDestroyImage destroy_image;
    PFN_vkAllocateMemory alloc_mem;
    PFN_vkFreeMemory free_mem;
    PFN_vkBindImageMemory bind_img_mem;
    PFN_vkBindImageMemory2 bind_img_mem2;
    PFN_vkBindImageMemory2KHR bind_img_mem2_khr;
    PFN_vkGetImageSubresourceLayout get_img_layout;
    PFN_vkGetMemoryFdKHR get_mem_fd;
    PFN_vkSetDebugUtilsObjectNameEXT set_debug_name;
    pthread_mutex_t mu;
    pthread_mutex_t slot_io_mu;
    struct tracked_mem *mems;
    struct tracked_img *imgs;
    struct dev_dispatch *next;
};

static pthread_mutex_t g_tables_mu = PTHREAD_MUTEX_INITIALIZER;
static struct inst_dispatch *g_insts = NULL;
static struct dev_dispatch *g_devs = NULL;

static void *dispatch_key(void *handle) {
    void *key = NULL;
    memcpy(&key, handle, sizeof(key));
    return key;
}

static struct inst_dispatch *find_inst(void *handle, bool remove_entry) {
    if (!handle) return NULL;
    void *key = dispatch_key(handle);
    pthread_mutex_lock(&g_tables_mu);
    struct inst_dispatch **p = &g_insts;
    while (*p && (*p)->key != key) p = &(*p)->next;
    struct inst_dispatch *found = *p;
    if (found && remove_entry) *p = found->next;
    pthread_mutex_unlock(&g_tables_mu);
    return found;
}

static struct dev_dispatch *find_dev(void *handle, bool remove_entry) {
    if (!handle) return NULL;
    void *key = dispatch_key(handle);
    pthread_mutex_lock(&g_tables_mu);
    struct dev_dispatch **p = &g_devs;
    while (*p && (*p)->key != key) p = &(*p)->next;
    struct dev_dispatch *found = *p;
    if (found && remove_entry) *p = found->next;
    pthread_mutex_unlock(&g_tables_mu);
    return found;
}

static const char *slot_socket_path(void) {
    const char *p = getenv("CRANVR_SLOT_SOCKET");
    return (p && p[0] != '\0') ? p : NULL;
}

static void put_le16(uint8_t *dst, uint16_t v) {
    dst[0] = (uint8_t)(v & 0xFFu);
    dst[1] = (uint8_t)((v >> 8) & 0xFFu);
}

static void put_le32(uint8_t *dst, uint32_t v) {
    dst[0] = (uint8_t)(v & 0xFFu);
    dst[1] = (uint8_t)((v >> 8) & 0xFFu);
    dst[2] = (uint8_t)((v >> 16) & 0xFFu);
    dst[3] = (uint8_t)((v >> 24) & 0xFFu);
}

static void put_le64(uint8_t *dst, uint64_t v) {
    put_le32(dst, (uint32_t)(v & 0xFFFFFFFFu));
    put_le32(dst + 4, (uint32_t)(v >> 32));
}

static void encode_slot_msg(uint8_t out[CRANVR_SLOT_MSG_LEN], uint16_t op,
                            uint32_t slot_id, uint32_t pitch,
                            uint64_t mem_size, uint64_t offset) {
    memset(out, 0, CRANVR_SLOT_MSG_LEN);
    put_le32(out + 0, CRANVR_SLOT_MAGIC);
    put_le16(out + 4, CRANVR_SLOT_VERSION);
    put_le16(out + 6, op);
    put_le32(out + 8, slot_id);
    put_le32(out + 12, pitch);
    put_le64(out + 16, mem_size);
    put_le64(out + 24, offset);
}

static int connect_slot_socket(const char *path, bool retry_transient) {
    size_t plen = strlen(path);
    struct sockaddr_un sa;
    if (plen == 0 || plen >= sizeof(sa.sun_path)) return -1;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    memcpy(sa.sun_path, path, plen + 1);

    const int max_attempts = retry_transient ? 10 : 1;
    for (int attempt = 0; attempt < max_attempts; attempt++) {
        int s = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (s < 0) return -1;
        struct timeval tv = { .tv_sec = 2, .tv_usec = 0 };
        (void)setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
        (void)setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
        if (connect(s, (struct sockaddr *)&sa, sizeof(sa)) == 0) {
            return s;
        }
        int err = errno;
        close(s);
        if (!retry_transient || (err != ENOENT && err != ECONNREFUSED && err != EAGAIN)
            || attempt + 1 == max_attempts) {
            return -1;
        }
        struct timespec ts = { .tv_sec = 0, .tv_nsec = 50L * 1000L * 1000L };
        nanosleep(&ts, NULL);
    }
    return -1;
}

static bool send_slot_register(const char *sock_path, uint32_t slot_id, uint32_t pitch,
                               uint64_t mem_size, uint64_t offset, int fd) {
    int s = connect_slot_socket(sock_path, true);
    if (s < 0) return false;
    uint8_t msg[CRANVR_SLOT_MSG_LEN];
    encode_slot_msg(msg, CRANVR_SLOT_OP_REGISTER, slot_id, pitch, mem_size, offset);

    struct iovec iov = { .iov_base = msg, .iov_len = sizeof(msg) };
    union {
        char buf[CMSG_SPACE(sizeof(int))];
        struct cmsghdr align;
    } cbuf;
    memset(&cbuf, 0, sizeof(cbuf));
    struct msghdr mh;
    memset(&mh, 0, sizeof(mh));
    mh.msg_iov = &iov;
    mh.msg_iovlen = 1;
    mh.msg_control = cbuf.buf;
    mh.msg_controllen = sizeof(cbuf.buf);
    struct cmsghdr *cm = CMSG_FIRSTHDR(&mh);
    cm->cmsg_level = SOL_SOCKET;
    cm->cmsg_type = SCM_RIGHTS;
    cm->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(cm), &fd, sizeof(int));

    ssize_t wr;
    do {
        wr = sendmsg(s, &mh, MSG_NOSIGNAL);
    } while (wr < 0 && errno == EINTR);
    size_t sent = (wr > 0) ? (size_t)wr : 0;
    while (sent > 0 && sent < sizeof(msg)) {
        ssize_t n = send(s, msg + sent, sizeof(msg) - sent, MSG_NOSIGNAL);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        sent += (size_t)n;
    }
    bool ok = false;
    if (sent == sizeof(msg)) {
        uint8_t ack = 0xFFu;
        ssize_t rd;
        do {
            rd = recv(s, &ack, 1, 0);
        } while (rd < 0 && errno == EINTR);
        ok = (rd == 1 && ack == CRANVR_SLOT_STATUS_OK);
    }
    close(s);
    return ok;
}

static bool send_slot_unregister(const char *sock_path, uint32_t slot_id) {
    if (!sock_path) return false;
    int s = connect_slot_socket(sock_path, false);
    if (s < 0) return false;
    uint8_t msg[CRANVR_SLOT_MSG_LEN];
    encode_slot_msg(msg, CRANVR_SLOT_OP_UNREG, slot_id, 0, 0, 0);
    size_t off = 0;
    while (off < sizeof(msg)) {
        ssize_t wr = send(s, msg + off, sizeof(msg) - off, MSG_NOSIGNAL);
        if (wr < 0 && errno == EINTR) continue;
        if (wr <= 0) break;
        off += (size_t)wr;
    }
    bool ok = false;
    if (off == sizeof(msg)) {
        uint8_t ack = 0xFFu;
        ssize_t rd;
        do {
            rd = recv(s, &ack, 1, 0);
        } while (rd < 0 && errno == EINTR);
        ok = (rd == 1 && ack == CRANVR_SLOT_STATUS_OK);
    }
    close(s);
    if (!ok) {
        fprintf(stderr, "cranvr-vk-layer: unregister slot %u failed on %s\n", slot_id, sock_path);
    }
    return ok;
}

static bool parse_slot_tag(const char *name, uint32_t *out_slot) {
    if (!name) return false;
    const size_t plen = sizeof(CRANVR_TAG_PREFIX) - 1;
    if (strncmp(name, CRANVR_TAG_PREFIX, plen) != 0) return false;
    const char *p = name + plen;
    if (p[0] < '0' || p[0] > '7') return false;
    if (p[1] != '\0') {
        /* DXVK appends a resource cookie suffix: "cranvr_stereo_slot_0 (11)". */
        if (p[1] != ' ' || p[2] != '(') return false;
        const char *q = p + 3;
        if (*q < '0' || *q > '9') return false;
        while (*q >= '0' && *q <= '9') q++;
        if (q[0] != ')' || q[1] != '\0') return false;
    }
    *out_slot = (uint32_t)(p[0] - '0');
    return true;
}

static VkExternalMemoryHandleTypeFlags find_image_export_types(const VkImageCreateInfo *info) {
    const VkBaseInStructure *cur = (const VkBaseInStructure *)info->pNext;
    while (cur) {
        if (cur->sType == VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO) {
            const VkExternalMemoryImageCreateInfo *em = (const VkExternalMemoryImageCreateInfo *)cur;
            return em->handleTypes;
        }
        cur = cur->pNext;
    }
    return 0;
}

static VkExternalMemoryHandleTypeFlags find_mem_export_types(const VkMemoryAllocateInfo *info) {
    const VkBaseInStructure *cur = (const VkBaseInStructure *)info->pNext;
    while (cur) {
        if (cur->sType == VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO) {
            const VkExportMemoryAllocateInfo *ex = (const VkExportMemoryAllocateInfo *)cur;
            return ex->handleTypes;
        }
        cur = cur->pNext;
    }
    return 0;
}

static VkResult layer_create_image(VkDevice dev, const VkImageCreateInfo *info,
                                   const VkAllocationCallbacks *alloc, VkImage *out_img) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = d->create_image(dev, info, alloc, out_img);
    if (res != VK_SUCCESS || !slot_socket_path()) return res;
    VkExternalMemoryHandleTypeFlags ext = find_image_export_types(info);
    if (ext == 0) return res;

    struct tracked_img *rec = calloc(1, sizeof(*rec));
    if (rec) {
        rec->img = *out_img;
        rec->tiling = info->tiling;
        rec->export_types = ext;
        rec->pending_slot = -1;
        rec->registered_slot = -1;
        pthread_mutex_lock(&d->mu);
        rec->next = d->imgs;
        d->imgs = rec;
        pthread_mutex_unlock(&d->mu);
    }
    return res;
}

static void layer_destroy_image(VkDevice dev, VkImage img, const VkAllocationCallbacks *alloc) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (img != VK_NULL_HANDLE) {
        /* Serialize slot socket teardown with concurrent replacements so a late
         * unregister of a previous image cannot race and remove a newly bound slot. */
        pthread_mutex_lock(&d->slot_io_mu);
        int32_t unreg_slot = -1;
        pthread_mutex_lock(&d->mu);
        struct tracked_img **p = &d->imgs;
        while (*p && (*p)->img != img) p = &(*p)->next;
        if (*p) {
            struct tracked_img *dead = *p;
            *p = dead->next;
            unreg_slot = dead->registered_slot;
            if (unreg_slot >= 0) {
                for (struct tracked_mem *m = d->mems; m; m = m->next) {
                    if (m->mem == dead->bound_mem && m->registered_slot == unreg_slot) {
                        m->registered_slot = -1;
                    }
                }
            }
            free(dead);
        }
        pthread_mutex_unlock(&d->mu);
        if (unreg_slot >= 0) {
            (void)send_slot_unregister(slot_socket_path(), (uint32_t)unreg_slot);
        }
        pthread_mutex_unlock(&d->slot_io_mu);
    }
    d->destroy_image(dev, img, alloc);
}

static VkResult layer_alloc_memory(VkDevice dev, const VkMemoryAllocateInfo *info,
                                   const VkAllocationCallbacks *alloc, VkDeviceMemory *out_mem) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = d->alloc_mem(dev, info, alloc, out_mem);
    if (res != VK_SUCCESS || !slot_socket_path()) return res;
    VkExternalMemoryHandleTypeFlags ext = find_mem_export_types(info);
    if (ext == 0) return res;

    struct tracked_mem *rec = calloc(1, sizeof(*rec));
    if (rec) {
        rec->mem = *out_mem;
        rec->size = (uint64_t)info->allocationSize;
        rec->export_types = ext;
        rec->registered_slot = -1;
        pthread_mutex_lock(&d->mu);
        rec->next = d->mems;
        d->mems = rec;
        pthread_mutex_unlock(&d->mu);
    }
    return res;
}

static void layer_free_memory(VkDevice dev, VkDeviceMemory mem, const VkAllocationCallbacks *alloc) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (mem != VK_NULL_HANDLE) {
        pthread_mutex_lock(&d->slot_io_mu);
        int32_t unreg_slot = -1;
        pthread_mutex_lock(&d->mu);
        struct tracked_mem **p = &d->mems;
        while (*p && (*p)->mem != mem) p = &(*p)->next;
        if (*p) {
            struct tracked_mem *dead = *p;
            *p = dead->next;
            unreg_slot = dead->registered_slot;
            for (struct tracked_img *im = d->imgs; im; im = im->next) {
                if (im->bound && im->bound_mem == mem) {
                    im->bound = false;
                    im->bound_mem = VK_NULL_HANDLE;
                    if (im->registered_slot == unreg_slot) im->registered_slot = -1;
                }
            }
            free(dead);
        }
        pthread_mutex_unlock(&d->mu);
        if (unreg_slot >= 0) {
            (void)send_slot_unregister(slot_socket_path(), (uint32_t)unreg_slot);
        }
        pthread_mutex_unlock(&d->slot_io_mu);
    }
    d->free_mem(dev, mem, alloc);
}

static void export_tagged_image(struct dev_dispatch *d, VkDevice dev, VkImage img, uint32_t slot_id);

static void record_bind(struct dev_dispatch *d, VkDevice dev, VkImage img,
                        VkDeviceMemory mem, uint64_t offset) {
    int32_t pending = -1;
    pthread_mutex_lock(&d->mu);
    for (struct tracked_img *im = d->imgs; im; im = im->next) {
        if (im->img == img) {
            im->bound = true;
            im->bound_mem = mem;
            im->bind_offset = offset;
            pending = im->pending_slot;
            im->pending_slot = -1;
            break;
        }
    }
    pthread_mutex_unlock(&d->mu);
    if (pending >= 0) {
        export_tagged_image(d, dev, img, (uint32_t)pending);
    }
}

static VkResult layer_bind_image_memory(VkDevice dev, VkImage img, VkDeviceMemory mem,
                                        VkDeviceSize offset) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = d->bind_img_mem(dev, img, mem, offset);
    if (res == VK_SUCCESS && slot_socket_path()) {
        record_bind(d, dev, img, mem, (uint64_t)offset);
    }
    return res;
}

static VkResult layer_bind_image_memory2_impl(VkDevice dev, uint32_t count,
                                              const VkBindImageMemoryInfo *infos, bool khr) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = khr ? d->bind_img_mem2_khr(dev, count, infos) : d->bind_img_mem2(dev, count, infos);
    if (res == VK_SUCCESS && slot_socket_path()) {
        for (uint32_t i = 0; i < count; i++) {
            record_bind(d, dev, infos[i].image, infos[i].memory, (uint64_t)infos[i].memoryOffset);
        }
    }
    return res;
}

static VkResult layer_bind_image_memory2(VkDevice dev, uint32_t count,
                                         const VkBindImageMemoryInfo *infos) {
    return layer_bind_image_memory2_impl(dev, count, infos, false);
}

static VkResult layer_bind_image_memory2_khr(VkDevice dev, uint32_t count,
                                             const VkBindImageMemoryInfo *infos) {
    return layer_bind_image_memory2_impl(dev, count, infos, true);
}

static void export_tagged_image(struct dev_dispatch *d, VkDevice dev, VkImage img, uint32_t slot_id) {
    const char *sock_path = slot_socket_path();
    if (!sock_path || !d->get_mem_fd) return;

    VkDeviceMemory mem = VK_NULL_HANDLE;
    uint64_t mem_size = 0;
    uint64_t offset = 0;
    VkImageTiling tiling = VK_IMAGE_TILING_OPTIMAL;
    VkExternalMemoryHandleTypeFlags common_types = 0;

    bool deferred_unbound = false;
    pthread_mutex_lock(&d->mu);
    struct tracked_img *found_img = NULL;
    struct tracked_mem *found_mem = NULL;
    for (struct tracked_img *im = d->imgs; im; im = im->next) {
        if (im->img == img) {
            found_img = im;
            break;
        }
    }
    if (found_img && !found_img->bound) {
        found_img->pending_slot = (int32_t)slot_id;
        deferred_unbound = true;
    } else if (found_img && found_img->bound) {
        for (struct tracked_mem *m = d->mems; m; m = m->next) {
            if (m->mem == found_img->bound_mem) {
                found_mem = m;
                break;
            }
        }
    }
    if (found_img && found_mem) {
        common_types = found_img->export_types & found_mem->export_types;
        mem = found_mem->mem;
        mem_size = found_mem->size;
        offset = found_img->bind_offset;
        tiling = found_img->tiling;
    }
    pthread_mutex_unlock(&d->mu);
    if (deferred_unbound) return;

    VkExternalMemoryHandleTypeFlagBits chosen = 0;
    if (common_types & VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT) {
        chosen = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
    } else if (common_types & VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT) {
        chosen = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
    }
    if (!chosen || mem == VK_NULL_HANDLE || mem_size == 0) {
        fprintf(stderr, "cranvr-vk-layer: slot %u image lacks exportable FD backing (common=0x%x)\n",
                slot_id, common_types);
        return;
    }

    uint32_t pitch = 0;
    if (tiling == VK_IMAGE_TILING_LINEAR) {
        if (!d->get_img_layout) return;
        VkImageSubresource sub = { .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT, .mipLevel = 0, .arrayLayer = 0 };
        VkSubresourceLayout lay;
        memset(&lay, 0, sizeof(lay));
        d->get_img_layout(dev, img, &sub, &lay);
        if (lay.rowPitch == 0 || lay.rowPitch > UINT32_MAX) return;
        pitch = (uint32_t)lay.rowPitch;
        offset += (uint64_t)lay.offset;
    } else if (offset != 0) {
        fprintf(stderr, "cranvr-vk-layer: tiled slot %u requires dedicated offset 0 (got %llu)\n",
                slot_id, (unsigned long long)offset);
        return;
    }

    VkMemoryGetFdInfoKHR gfi = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR,
        .memory = mem,
        .handleType = chosen,
    };
    int fd = -1;
    VkResult r = d->get_mem_fd(dev, &gfi, &fd);
    if (r != VK_SUCCESS || fd < 0) {
        fprintf(stderr, "cranvr-vk-layer: vkGetMemoryFdKHR failed for slot %u (rc=%d)\n",
                slot_id, (int)r);
        return;
    }
    pthread_mutex_lock(&d->slot_io_mu);
    bool sent = send_slot_register(sock_path, slot_id, pitch, mem_size, offset, fd);
    close(fd);
    if (!sent) {
        pthread_mutex_unlock(&d->slot_io_mu);
        fprintf(stderr, "cranvr-vk-layer: failed to register slot %u on %s\n", slot_id, sock_path);
        return;
    }

    pthread_mutex_lock(&d->mu);
    for (struct tracked_img *im = d->imgs; im; im = im->next) {
        if (im->img == img) {
            im->registered_slot = (int32_t)slot_id;
        } else if (im->registered_slot == (int32_t)slot_id) {
            im->registered_slot = -1;
        }
    }
    for (struct tracked_mem *m = d->mems; m; m = m->next) {
        if (m->mem == mem) {
            m->registered_slot = (int32_t)slot_id;
        } else if (m->registered_slot == (int32_t)slot_id) {
            m->registered_slot = -1;
        }
    }
    pthread_mutex_unlock(&d->mu);
    pthread_mutex_unlock(&d->slot_io_mu);
}

static VkResult layer_set_debug_utils_object_name(VkDevice dev,
                                                  const VkDebugUtilsObjectNameInfoEXT *info) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (!d) return VK_SUCCESS;
    VkResult res = VK_SUCCESS;
    if (d->set_debug_name) {
        res = d->set_debug_name(dev, info);
    }
    uint32_t slot_id = 0;
    if (info && info->objectType == VK_OBJECT_TYPE_IMAGE
        && parse_slot_tag(info->pObjectName, &slot_id)) {
        export_tagged_image(d, dev, (VkImage)(uintptr_t)info->objectHandle, slot_id);
    }
    return res;
}

static VkResult layer_create_instance(const VkInstanceCreateInfo *info,
                                      const VkAllocationCallbacks *alloc, VkInstance *out) {
    VkLayerInstanceCreateInfo *link = (void *)info->pNext;
    while (link && (link->sType != VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO
                    || link->function != VK_LAYER_LINK_INFO)) {
        link = (void *)link->pNext;
    }
    if (!link || !link->u.pLayerInfo) return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetInstanceProcAddr gipa = link->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    link->u.pLayerInfo = link->u.pLayerInfo->pNext;
    PFN_vkCreateInstance create = (PFN_vkCreateInstance)gipa(NULL, "vkCreateInstance");
    if (!create) return VK_ERROR_INITIALIZATION_FAILED;

    struct inst_dispatch *d = calloc(1, sizeof(*d));
    if (!d) return VK_ERROR_OUT_OF_HOST_MEMORY;
    VkResult res = create(info, alloc, out);
    if (res != VK_SUCCESS) {
        free(d);
        return res;
    }
    d->key = dispatch_key(*out);
    d->instance = *out;
    for (uint32_t i = 0; i < info->enabledExtensionCount; i++) {
        if (info->ppEnabledExtensionNames[i]
            && !strcmp(info->ppEnabledExtensionNames[i], VK_EXT_DEBUG_UTILS_EXTENSION_NAME)) {
            d->debug_utils_enabled = true;
            break;
        }
    }
    d->gipa = gipa;
    d->destroy_instance = (PFN_vkDestroyInstance)gipa(*out, "vkDestroyInstance");
    d->set_debug_name = (PFN_vkSetDebugUtilsObjectNameEXT)gipa(*out, "vkSetDebugUtilsObjectNameEXT");
    pthread_mutex_lock(&g_tables_mu);
    d->next = g_insts;
    g_insts = d;
    pthread_mutex_unlock(&g_tables_mu);
    return res;
}

static void layer_destroy_instance(VkInstance inst, const VkAllocationCallbacks *alloc) {
    struct inst_dispatch *d = find_inst(inst, true);
    if (!d) return;
    if (d->destroy_instance) d->destroy_instance(inst, alloc);
    free(d);
}

static VkResult layer_create_device(VkPhysicalDevice phys, const VkDeviceCreateInfo *info,
                                    const VkAllocationCallbacks *alloc, VkDevice *out) {
    VkLayerDeviceCreateInfo *link = (void *)info->pNext;
    while (link && (link->sType != VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO
                    || link->function != VK_LAYER_LINK_INFO)) {
        link = (void *)link->pNext;
    }
    struct inst_dispatch *parent = find_inst(phys, false);
    if (!link || !link->u.pLayerInfo || !parent) return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetInstanceProcAddr gipa = link->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    PFN_vkGetDeviceProcAddr gdpa = link->u.pLayerInfo->pfnNextGetDeviceProcAddr;
    link->u.pLayerInfo = link->u.pLayerInfo->pNext;
    PFN_vkCreateDevice create = (PFN_vkCreateDevice)gipa(parent->instance, "vkCreateDevice");
    if (!create || !gdpa) return VK_ERROR_INITIALIZATION_FAILED;

    struct dev_dispatch *d = calloc(1, sizeof(*d));
    if (!d) return VK_ERROR_OUT_OF_HOST_MEMORY;
    VkResult res = create(phys, info, alloc, out);
    if (res != VK_SUCCESS) {
        free(d);
        return res;
    }
    d->key = dispatch_key(*out);
    d->dev = *out;
    d->inst = parent;
    d->gdpa = gdpa;
    d->destroy_device = (PFN_vkDestroyDevice)gdpa(*out, "vkDestroyDevice");
    d->create_image = (PFN_vkCreateImage)gdpa(*out, "vkCreateImage");
    d->destroy_image = (PFN_vkDestroyImage)gdpa(*out, "vkDestroyImage");
    d->alloc_mem = (PFN_vkAllocateMemory)gdpa(*out, "vkAllocateMemory");
    d->free_mem = (PFN_vkFreeMemory)gdpa(*out, "vkFreeMemory");
    d->bind_img_mem = (PFN_vkBindImageMemory)gdpa(*out, "vkBindImageMemory");
    d->bind_img_mem2 = (PFN_vkBindImageMemory2)gdpa(*out, "vkBindImageMemory2");
    d->bind_img_mem2_khr = (PFN_vkBindImageMemory2KHR)gdpa(*out, "vkBindImageMemory2KHR");
    d->get_img_layout = (PFN_vkGetImageSubresourceLayout)gdpa(*out, "vkGetImageSubresourceLayout");
    d->get_mem_fd = (PFN_vkGetMemoryFdKHR)gdpa(*out, "vkGetMemoryFdKHR");
    d->set_debug_name = (PFN_vkSetDebugUtilsObjectNameEXT)gdpa(*out, "vkSetDebugUtilsObjectNameEXT");
    if (!d->set_debug_name) d->set_debug_name = parent->set_debug_name;
    pthread_mutex_init(&d->mu, NULL);
    pthread_mutex_init(&d->slot_io_mu, NULL);

    pthread_mutex_lock(&g_tables_mu);
    d->next = g_devs;
    g_devs = d;
    pthread_mutex_unlock(&g_tables_mu);
    return res;
}

static void layer_destroy_device(VkDevice dev, const VkAllocationCallbacks *alloc) {
    struct dev_dispatch *d = find_dev(dev, true);
    if (!d) return;
    bool unreg[CRANVR_MAX_SLOTS];
    memset(unreg, 0, sizeof(unreg));
    pthread_mutex_lock(&d->slot_io_mu);
    pthread_mutex_lock(&d->mu);
    while (d->imgs) {
        struct tracked_img *im = d->imgs;
        d->imgs = im->next;
        if (im->registered_slot >= 0 && im->registered_slot < (int32_t)CRANVR_MAX_SLOTS) {
            unreg[im->registered_slot] = true;
        }
        free(im);
    }
    while (d->mems) {
        struct tracked_mem *m = d->mems;
        d->mems = m->next;
        if (m->registered_slot >= 0 && m->registered_slot < (int32_t)CRANVR_MAX_SLOTS) {
            unreg[m->registered_slot] = true;
        }
        free(m);
    }
    pthread_mutex_unlock(&d->mu);
    const char *sock = slot_socket_path();
    for (uint32_t i = 0; i < CRANVR_MAX_SLOTS; i++) {
        if (unreg[i]) (void)send_slot_unregister(sock, i);
    }
    pthread_mutex_unlock(&d->slot_io_mu);
    if (d->destroy_device) d->destroy_device(dev, alloc);
    pthread_mutex_destroy(&d->slot_io_mu);
    pthread_mutex_destroy(&d->mu);
    free(d);
}

static PFN_vkVoidFunction intercept_dev(const char *name, PFN_vkVoidFunction next,
                                        bool debug_utils_enabled) {
    if (!strcmp(name, "vkSetDebugUtilsObjectNameEXT")) {
        return (next || debug_utils_enabled)
            ? (PFN_vkVoidFunction)layer_set_debug_utils_object_name
            : NULL;
    }
    if (!next) return NULL;
    if (!strcmp(name, "vkDestroyDevice")) return (PFN_vkVoidFunction)layer_destroy_device;
    if (!strcmp(name, "vkCreateImage")) return (PFN_vkVoidFunction)layer_create_image;
    if (!strcmp(name, "vkDestroyImage")) return (PFN_vkVoidFunction)layer_destroy_image;
    if (!strcmp(name, "vkAllocateMemory")) return (PFN_vkVoidFunction)layer_alloc_memory;
    if (!strcmp(name, "vkFreeMemory")) return (PFN_vkVoidFunction)layer_free_memory;
    if (!strcmp(name, "vkBindImageMemory")) return (PFN_vkVoidFunction)layer_bind_image_memory;
    if (!strcmp(name, "vkBindImageMemory2")) return (PFN_vkVoidFunction)layer_bind_image_memory2;
    if (!strcmp(name, "vkBindImageMemory2KHR")) return (PFN_vkVoidFunction)layer_bind_image_memory2_khr;
    return next;
}

__attribute__((visibility("default"))) VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL
cranvr_vk_layer_GetDeviceProcAddr(VkDevice dev, const char *name) {
    if (!strcmp(name, "vkGetDeviceProcAddr")) return (PFN_vkVoidFunction)cranvr_vk_layer_GetDeviceProcAddr;
    if (!dev) return NULL;
    struct dev_dispatch *d = find_dev(dev, false);
    if (!d) return NULL;
    return intercept_dev(name, d->gdpa(dev, name), d->inst && d->inst->debug_utils_enabled);
}

__attribute__((visibility("default"))) VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL
cranvr_vk_layer_GetInstanceProcAddr(VkInstance inst, const char *name) {
    if (!strcmp(name, "vkGetInstanceProcAddr")) return (PFN_vkVoidFunction)cranvr_vk_layer_GetInstanceProcAddr;
    if (!strcmp(name, "vkCreateInstance")) return (PFN_vkVoidFunction)layer_create_instance;
    if (!inst) return NULL;
    if (!strcmp(name, "vkGetDeviceProcAddr")) return (PFN_vkVoidFunction)cranvr_vk_layer_GetDeviceProcAddr;
    if (!strcmp(name, "vkCreateDevice")) return (PFN_vkVoidFunction)layer_create_device;
    if (!strcmp(name, "vkDestroyInstance")) return (PFN_vkVoidFunction)layer_destroy_instance;
    struct inst_dispatch *d = find_inst(inst, false);
    if (!d) return NULL;
    return intercept_dev(name, d->gipa(inst, name), d->debug_utils_enabled);
}

__attribute__((visibility("default"))) VKAPI_ATTR VkResult VKAPI_CALL
vkNegotiateLoaderLayerInterfaceVersion(VkNegotiateLayerInterface *pVersionStruct) {
    if (!pVersionStruct || pVersionStruct->sType != LAYER_NEGOTIATE_INTERFACE_STRUCT) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (pVersionStruct->loaderLayerInterfaceVersion > 2) {
        pVersionStruct->loaderLayerInterfaceVersion = 2;
    }
    pVersionStruct->pfnGetInstanceProcAddr = cranvr_vk_layer_GetInstanceProcAddr;
    pVersionStruct->pfnGetDeviceProcAddr = cranvr_vk_layer_GetDeviceProcAddr;
    pVersionStruct->pfnGetPhysicalDeviceProcAddr = NULL;
    return VK_SUCCESS;
}
