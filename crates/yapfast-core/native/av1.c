/* Decoding AV1 someone streams through Go Live, with the dav1d inside
 * Yapfast's libwebrtc archive, which video.c plays AV1 files with. The same
 * interface as decode.c: whole temporal units in, I420 planes out, valid
 * until the next call on the decoder. A unit's last OBU may give no size,
 * as DAVE leaves it; dav1d reads it to the end of the unit. */
#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "dav1d/dav1d.h"

/* The widest or tallest picture a stream may send, as in decode.c. */
enum { MAX_SIDE = 8192 };

struct yapfast_av1 {
  Dav1dContext *context;
  Dav1dPicture picture;
  int holds;
  unsigned char *conv;
  size_t conv_size;
};

enum {
  YAPFAST_COLOR_BT601 = 0,
  YAPFAST_COLOR_BT709 = 1,
  YAPFAST_COLOR_BT2020 = 2,
  YAPFAST_COLOR_FULL_RANGE = 4,
};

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

static inline unsigned char round10_to_8(uint16_t sample) {
  unsigned int rounded = ((unsigned int)sample + 2u) >> 2;
  return (unsigned char)(rounded > 255u ? 255u : rounded);
}

static unsigned int av1_picture_color(const Dav1dPicture *p, int height) {
  unsigned int matrix = height >= 720 ? YAPFAST_COLOR_BT709 : YAPFAST_COLOR_BT601;
  int full = 0;
  if (p->seq_hdr) {
    switch (p->seq_hdr->mtrx) {
      case DAV1D_MC_BT709:
        matrix = YAPFAST_COLOR_BT709;
        break;
      case DAV1D_MC_BT2020_NCL:
      case DAV1D_MC_BT2020_CL:
        matrix = YAPFAST_COLOR_BT2020;
        break;
      case DAV1D_MC_BT601:
      case DAV1D_MC_BT470BG:
      case DAV1D_MC_FCC:
        matrix = YAPFAST_COLOR_BT601;
        break;
      default:
        break;
    }
    full = p->seq_hdr->color_range != 0;
  }
  return matrix | (full ? YAPFAST_COLOR_FULL_RANGE : 0u);
}

void yapfast_av1_free(struct yapfast_av1 *decoder) {
  if (!decoder) return;
  if (decoder->holds) dav1d_picture_unref(&decoder->picture);
  dav1d_close(&decoder->context);
  free(decoder->conv);
  free(decoder);
}

struct yapfast_av1 *yapfast_av1_new(unsigned threads) {
  struct yapfast_av1 *decoder = calloc(1, sizeof *decoder);
  if (!decoder) return NULL;
  Dav1dSettings settings;
  dav1d_default_settings(&settings);
  settings.n_threads = (int)threads;
  /* A picture out for each unit in, as soon as it's decoded. */
  settings.max_frame_delay = 1;
  settings.frame_size_limit = (unsigned)MAX_SIDE * MAX_SIDE;
  /* Only the highest spatial layer, should a stream have more. */
  settings.all_layers = 0;
  /* Damaged units return errors; dav1d needn't print them too. */
  settings.logger.callback = NULL;
  if (dav1d_open(&decoder->context, &settings) < 0) {
    free(decoder);
    return NULL;
  }
  return decoder;
}

void yapfast_av1_flush(struct yapfast_av1 *decoder) {
  if (!decoder || !decoder->context) return;
  if (decoder->holds) {
    dav1d_picture_unref(&decoder->picture);
    decoder->holds = 0;
  }
  dav1d_flush(decoder->context);
}

static int export_av1_picture(struct yapfast_av1 *decoder, struct yapfast_picture *picture) {
  const Dav1dPicture *p = &decoder->picture;
  if (p->p.layout != DAV1D_PIXEL_LAYOUT_I420 || p->p.w <= 0 || p->p.h <= 0 ||
      p->p.w > MAX_SIDE || p->p.h > MAX_SIDE || !p->data[0] || !p->data[1] || !p->data[2]) {
    return -2;
  }
  int w = p->p.w;
  int h = p->p.h;
  int cw = (w + 1) / 2;
  int ch = (h + 1) / 2;
  if (p->p.bpc == 8) {
    if (p->stride[0] < w || p->stride[1] < cw) return -2;
    picture->width = w;
    picture->height = h;
    picture->y = p->data[0];
    picture->u = p->data[1];
    picture->v = p->data[2];
    picture->y_stride = (int)p->stride[0];
    picture->u_stride = (int)p->stride[1];
    picture->v_stride = (int)p->stride[1];
    picture->color = av1_picture_color(p, h);
    return 1;
  }
  if (p->p.bpc == 10) {
    if (p->stride[0] < (ptrdiff_t)w * 2 || p->stride[1] < (ptrdiff_t)cw * 2) return -2;
    size_t luma = (size_t)w * (size_t)h;
    size_t chroma = (size_t)cw * (size_t)ch;
    size_t needed = luma + chroma * 2;
    if (decoder->conv_size < needed) {
      unsigned char *grown = realloc(decoder->conv, needed);
      if (!grown) return -3;
      decoder->conv = grown;
      decoder->conv_size = needed;
    }
    unsigned char *dst_y = decoder->conv;
    unsigned char *dst_u = dst_y + luma;
    unsigned char *dst_v = dst_u + chroma;
    for (int row = 0; row < h; ++row) {
      const unsigned char *src = (const unsigned char *)p->data[0] + (size_t)row * (size_t)p->stride[0];
      unsigned char *dst = dst_y + (size_t)row * (size_t)w;
      for (int col = 0; col < w; ++col) {
        uint16_t sample = (uint16_t)src[col * 2] | ((uint16_t)src[col * 2 + 1] << 8);
        dst[col] = round10_to_8(sample);
      }
    }
    for (int row = 0; row < ch; ++row) {
      const unsigned char *su = (const unsigned char *)p->data[1] + (size_t)row * (size_t)p->stride[1];
      const unsigned char *sv = (const unsigned char *)p->data[2] + (size_t)row * (size_t)p->stride[1];
      unsigned char *du = dst_u + (size_t)row * (size_t)cw;
      unsigned char *dv = dst_v + (size_t)row * (size_t)cw;
      for (int col = 0; col < cw; ++col) {
        uint16_t u10 = (uint16_t)su[col * 2] | ((uint16_t)su[col * 2 + 1] << 8);
        uint16_t v10 = (uint16_t)sv[col * 2] | ((uint16_t)sv[col * 2 + 1] << 8);
        du[col] = round10_to_8(u10);
        dv[col] = round10_to_8(v10);
      }
    }
    picture->width = w;
    picture->height = h;
    picture->y = dst_y;
    picture->u = dst_u;
    picture->v = dst_v;
    picture->y_stride = w;
    picture->u_stride = cw;
    picture->v_stride = cw;
    picture->color = av1_picture_color(p, h);
    return 1;
  }
  return -2;
}

int yapfast_av1_receive(struct yapfast_av1 *decoder, struct yapfast_picture *picture) {
  if (!decoder || !decoder->context || !picture) return 0;
  if (decoder->holds) {
    dav1d_picture_unref(&decoder->picture);
    decoder->holds = 0;
  }
  int got = dav1d_get_picture(decoder->context, &decoder->picture);
  if (got == 0) {
    decoder->holds = 1;
    return export_av1_picture(decoder, picture);
  }
  if (got == DAV1D_ERR(EAGAIN)) return 0;
  return -1;
}

/* Decodes one temporal unit. Returns 1 with a picture, 0 when the decoder
 * has none yet, or a negative number when the unit couldn't be decoded. */
int yapfast_av1_decode(struct yapfast_av1 *decoder, const unsigned char *data, size_t size,
                       struct yapfast_picture *picture) {
  if (!decoder || !decoder->context || !data || !size || !picture) return -1;
  if (decoder->holds) {
    dav1d_picture_unref(&decoder->picture);
    decoder->holds = 0;
  }
  Dav1dData unit;
  uint8_t *copy = dav1d_data_create(&unit, size);
  if (!copy) return -3;
  memcpy(copy, data, size);
  int sent = dav1d_send_data(decoder->context, &unit);
  int got = dav1d_get_picture(decoder->context, &decoder->picture);
  /* dav1d held a picture back from before: with it taken, the unit fits. */
  if (sent == DAV1D_ERR(EAGAIN) && got == 0) {
    sent = dav1d_send_data(decoder->context, &unit);
  }
  dav1d_data_unref(&unit);
  if (got == 0) {
    decoder->holds = 1;
    int res = export_av1_picture(decoder, picture);
    if (sent < 0) {
      if (res == 1) return 3;
      if (res == 2) return 4;
    }
    return res;
  }
  if (sent < 0 && sent != DAV1D_ERR(EAGAIN)) return -1;
  if (got == DAV1D_ERR(EAGAIN)) return (sent == DAV1D_ERR(EAGAIN)) ? -1 : 0;
  return -1;
}
