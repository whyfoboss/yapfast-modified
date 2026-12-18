/* Showing a picture at the size it's shown: an I420 picture scaled and
 * converted to RGBA through the libyuv inside Yapfast's libwebrtc archive, into
 * buffers the caller keeps, so no frame needs a buffer of its own. */
#include <string.h>

#include "libyuv/convert_argb.h"
#include "libyuv/scale.h"

static void copy_plane(const unsigned char *src, int src_stride,
                       unsigned char *dst, int dst_stride,
                       int width, int height) {
  if (width <= 0 || height <= 0) return;
  if (src_stride == dst_stride && src_stride == width) {
    memcpy(dst, src, (size_t)width * (size_t)height);
    return;
  }
  for (int row = 0; row < height; ++row) {
    memcpy(dst + (size_t)row * (size_t)dst_stride,
           src + (size_t)row * (size_t)src_stride,
           (size_t)width);
  }
}

enum {
  YAPFAST_COLOR_BT601 = 0,
  YAPFAST_COLOR_BT709 = 1,
  YAPFAST_COLOR_BT2020 = 2,
  YAPFAST_COLOR_FULL_RANGE = 4,
};

/* The same layout as decode.c's. */
struct yapfast_picture {
  int width;
  int height;
  const unsigned char *y;
  const unsigned char *u;
  const unsigned char *v;
  int y_stride;
  int u_stride;
  int v_stride;
  unsigned int color;
};

static const struct YuvConstants *select_yvu_matrix(unsigned int color) {
  int full = (color & YAPFAST_COLOR_FULL_RANGE) != 0;
  switch (color & 3u) {
    case YAPFAST_COLOR_BT709:
      return full ? &kYvuF709Constants : &kYvuH709Constants;
    case YAPFAST_COLOR_BT2020:
      return full ? &kYvuV2020Constants : &kYvu2020Constants;
    default:
      return full ? &kYvuJPEGConstants : &kYvuI601Constants;
  }
}

/* Packed I420 keeps the decoder's samples intact across the process boundary. */
void yapfast_i420_pack(const struct yapfast_picture *picture, unsigned char *out,
                       int width, int height) {
  int chroma = (width + 1) / 2;
  int chroma_h = (height + 1) / 2;
  unsigned char *u = out + (size_t)width * (size_t)height;
  unsigned char *v = u + (size_t)chroma * (size_t)chroma_h;
  if (picture->width == width && picture->height == height) {
    copy_plane(picture->y, picture->y_stride, out, width, width, height);
    copy_plane(picture->u, picture->u_stride, u, chroma, chroma, chroma_h);
    copy_plane(picture->v, picture->v_stride, v, chroma, chroma, chroma_h);
    return;
  }
  I420Scale(picture->y, picture->y_stride, picture->u, picture->u_stride,
            picture->v, picture->v_stride, picture->width, picture->height,
            out, width, u, chroma, v, chroma, width, height,
            (picture->width > width || picture->height > height)
                ? kFilterBox
                : kFilterBilinear);
}

/* Scales `picture` into caller-owned I420 planes without allocating per frame. */
void yapfast_i420_scale(const struct yapfast_picture *picture,
                        unsigned char *dst_y, int dst_y_stride,
                        unsigned char *dst_u, int dst_u_stride,
                        unsigned char *dst_v, int dst_v_stride,
                        int width, int height) {
  if (picture->width == width && picture->height == height) {
    int chroma = (width + 1) / 2;
    int chroma_h = (height + 1) / 2;
    copy_plane(picture->y, picture->y_stride, dst_y, dst_y_stride, width, height);
    copy_plane(picture->u, picture->u_stride, dst_u, dst_u_stride, chroma, chroma_h);
    copy_plane(picture->v, picture->v_stride, dst_v, dst_v_stride, chroma, chroma_h);
    return;
  }
  I420Scale(picture->y, picture->y_stride, picture->u, picture->u_stride,
            picture->v, picture->v_stride, picture->width, picture->height,
            dst_y, dst_y_stride, dst_u, dst_u_stride, dst_v, dst_v_stride,
            width, height,
            (picture->width > width || picture->height > height)
                ? kFilterBox
                : kFilterBilinear);
}

/* Scales `picture` into `scratch`, an I420 buffer of `width` by `height`,
 * unless it's that size already, and converts it to RGBA in `rgba`, whose
 * rows are `stride` bytes apart. */
void yapfast_i420_to_rgba(const struct yapfast_picture *picture, unsigned char *scratch,
                       unsigned char *rgba, int stride, int width, int height) {
  const unsigned char *y = picture->y, *u = picture->u, *v = picture->v;
  int y_stride = picture->y_stride, u_stride = picture->u_stride, v_stride = picture->v_stride;
  if (picture->width != width || picture->height != height) {
    int chroma = (width + 1) / 2;
    unsigned char *sy = scratch;
    unsigned char *su = sy + (size_t)width * height;
    unsigned char *sv = su + (size_t)chroma * ((height + 1) / 2);
    I420Scale(y, y_stride, u, u_stride, v, v_stride, picture->width, picture->height, sy,
              width, su, chroma, sv, chroma, width, height,
              (picture->width > width || picture->height > height)
                  ? kFilterBox
                  : kFilterBilinear);
    y = sy;
    u = su;
    v = sv;
    y_stride = width;
    u_stride = chroma;
    v_stride = chroma;
  }
  const struct YuvConstants *matrix = select_yvu_matrix(picture->color);
  /* libyuv's ABGR is R, G, B, A in memory: ARGB with U and V swapped and
   * matching kYvu* matrix; bilinear 4:2:0 chroma filtering avoids blocky
   * color fringing on 720p stream text. */
  I420ToARGBMatrixFilter(y, y_stride, v, v_stride, u, u_stride, rgba, stride, matrix, width, height,
                         kFilterBilinear);
}
