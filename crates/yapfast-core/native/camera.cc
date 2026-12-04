/* Cameras through libwebrtc's video capture module, inside Yapfast's libwebrtc
 * archive: V4L2 on Linux, and DirectShow on Windows. Frames arrive raw from
 * the device (YUY2, MJPEG, NV12 and so on). The capture thread only copies
 * the newest raw frame; another thread converts it and invokes the sink. */
#include <stdint.h>
#include <string.h>

#include <algorithm>
#include <condition_variable>
#include <cstdlib>
#include <memory>
#include <mutex>
#include <thread>
#include <tuple>
#include <vector>

#include "libyuv/convert.h"
#include "libyuv/scale.h"
#include "modules/video_capture/raw_video_sink_interface.h"
#include "modules/video_capture/video_capture.h"
#include "modules/video_capture/video_capture_factory.h"

extern "C" {

/* The same layout as decode.c's: planes valid until the callback returns. */
struct yapfast_picture {
  int width;
  int height;
  const unsigned char *y;
  const unsigned char *u;
  const unsigned char *v;
  int y_stride;
  int u_stride;
  int v_stride;
};

typedef void (*yapfast_camera_frame)(void *user, const struct yapfast_picture *picture);

}  // extern "C"

namespace {

/* An I420 picture of one size, allocated once. */
struct Planes {
  int width = 0;
  int height = 0;
  std::vector<uint8_t> data;

  void resize(int w, int h) {
    if (w == width && h == height) return;
    width = w;
    height = h;
    data.assign((size_t)w * h + 2 * (size_t)((w + 1) / 2) * ((h + 1) / 2), 0);
  }
  uint8_t *y() { return data.data(); }
  uint8_t *u() { return y() + (size_t)width * height; }
  uint8_t *v() { return u() + (size_t)((width + 1) / 2) * ((height + 1) / 2); }
  int chroma_stride() const { return (width + 1) / 2; }

  yapfast_picture picture() {
    return yapfast_picture{width, height, y(), u(), v(), width, chroma_stride(), chroma_stride()};
  }
};

class Sink : public webrtc::RawVideoSinkInterface {
 public:
  Sink(int max_width, int max_height, yapfast_camera_frame frame, void *user)
      : max_width_(max_width), max_height_(max_height), frame_(frame), user_(user),
        worker_([this] { run(); }) {}

  ~Sink() override {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      stopped_ = true;
    }
    changed_.notify_one();
    worker_.join();
  }

  int32_t OnRawFrame(uint8_t *data, size_t length,
                     const webrtc::VideoCaptureCapability &info,
                     webrtc::VideoRotation, int64_t) override {
    if (!data || !length) return -1;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      next_.data.assign(data, data + length);
      next_.info = info;
      ready_ = true;
    }
    changed_.notify_one();
    return 0;
  }

 private:
  struct RawFrame {
    std::vector<uint8_t> data;
    webrtc::VideoCaptureCapability info;
  };

  void run() {
    RawFrame frame;
    for (;;) {
      {
        std::unique_lock<std::mutex> lock(mutex_);
        changed_.wait(lock, [this] { return stopped_ || ready_; });
        if (stopped_) return;
        // The swap returns the worker's previous buffer for the next capture.
        std::swap(frame, next_);
        ready_ = false;
      }
      deliver(frame);
    }
  }

  void deliver(const RawFrame &raw) {
    const auto &info = raw.info;
    int width = info.width;
    const int64_t abs_height = std::abs((int64_t)info.height);
    if (width <= 0 || abs_height == 0 || abs_height > INT32_MAX) return;
    int height = (int)abs_height;
    converted_.resize(width, height);
    // Devices fill in the size of formats such as YUY2 themselves.
    int failed = libyuv::ConvertToI420(
        raw.data.data(), raw.data.size(), converted_.y(), converted_.width, converted_.u(),
        converted_.chroma_stride(), converted_.v(), converted_.chroma_stride(), 0, 0,
        width, info.height, width, height, libyuv::kRotate0,
        webrtc::ConvertVideoType(info.videoType));
    if (failed) return;
    // A device that can't capture as small as asked is scaled down to fit,
    // keeping its shape, at even sizes as encoders want.
    double scale = std::min({1.0, (double)max_width_ / width, (double)max_height_ / height});
    int fit_width = std::max(2, (int)(width * scale) & ~1);
    int fit_height = std::max(2, (int)(height * scale) & ~1);
    yapfast_picture picture;
    if (fit_width == width && fit_height == height) {
      picture = converted_.picture();
    } else {
      scaled_.resize(fit_width, fit_height);
      libyuv::I420Scale(converted_.y(), converted_.width, converted_.u(),
                        converted_.chroma_stride(), converted_.v(),
                        converted_.chroma_stride(), width, height, scaled_.y(),
                        scaled_.width, scaled_.u(), scaled_.chroma_stride(), scaled_.v(),
                        scaled_.chroma_stride(), fit_width, fit_height,
                        libyuv::kFilterBox);
      picture = scaled_.picture();
    }
    frame_(user_, &picture);
  }

  int max_width_;
  int max_height_;
  yapfast_camera_frame frame_;
  void *user_;
  Planes converted_;
  Planes scaled_;
  std::mutex mutex_;
  std::condition_variable changed_;
  RawFrame next_;
  bool ready_ = false;
  bool stopped_ = false;
  std::thread worker_;
};

#ifdef _WIN32
constexpr int format_priority(webrtc::VideoType type) {
  using webrtc::VideoType;
  switch (type) {
    case VideoType::kNV12:
    case VideoType::kI420:
    case VideoType::kIYUV: return 0;
    case VideoType::kMJPEG: return 1;
    case VideoType::kYUY2: return 2;
    case VideoType::kUnknown: return 4;
    default: return 3;
  }
}

constexpr auto capability_rank(int width, int height, int fps, webrtc::VideoType format,
                               bool interlaced, int wanted_width, int wanted_height,
                               int wanted_fps) {
  auto distance = [](int64_t a, int64_t b) { return std::max(a, b) - std::min(a, b); };
  return std::tuple(std::max(0, wanted_fps - std::max(0, fps)),
                    distance(width, wanted_width) + distance(height, wanted_height),
                    interlaced, format_priority(format));
}

using webrtc::VideoType;
static_assert(capability_rank(1280, 720, 30, VideoType::kMJPEG, false, 1280, 720, 30) <
              capability_rank(1280, 720, 15, VideoType::kYUY2, false, 1280, 720, 30));
static_assert(capability_rank(1280, 720, 30, VideoType::kNV12, false, 1280, 720, 30) <
              capability_rank(1280, 720, 30, VideoType::kMJPEG, false, 1280, 720, 30));
static_assert(capability_rank(1280, 720, 30, VideoType::kMJPEG, false, 1280, 720, 30) <
              capability_rank(1280, 720, 30, VideoType::kYUY2, false, 1280, 720, 30));
#endif

}  // namespace

struct yapfast_camera {
  webrtc::scoped_refptr<webrtc::VideoCaptureModule> module;
  std::unique_ptr<Sink> sink;
};

extern "C" {

typedef void (*yapfast_camera_each)(void *user, const char *name, const char *id);

/* Calls `each` with the name and the id that opens it of each camera on this
 * system, from one look at the devices. */
void yapfast_camera_list(yapfast_camera_each each, void *user) {
  std::unique_ptr<webrtc::VideoCaptureModule::DeviceInfo> info(
      webrtc::VideoCaptureFactory::CreateDeviceInfo());
  if (!info) return;
  uint32_t count = info->NumberOfDevices();
  for (uint32_t index = 0; index < count; index++) {
    char name[256] = {0};
    char id[1024] = {0};
    if (info->GetDeviceName(index, name, sizeof name, id, sizeof id) == 0) {
      each(user, name, id);
    }
  }
}

/* Opens the camera with `id` and calls `frame` with each picture, at most
 * `width` by `height` and `fps` a second, until yapfast_camera_close. */
struct yapfast_camera *yapfast_camera_open(const char *id, int width, int height, int fps,
                                     yapfast_camera_frame frame, void *user) {
  std::unique_ptr<webrtc::VideoCaptureModule::DeviceInfo> info(
      webrtc::VideoCaptureFactory::CreateDeviceInfo());
  if (!info) return nullptr;
  webrtc::VideoCaptureCapability wanted;
  wanted.width = width;
  wanted.height = height;
  wanted.maxFPS = fps;
  webrtc::VideoCaptureCapability chosen = wanted;
#ifdef _WIN32
  const int count = info->NumberOfCapabilities(id);
  bool found = false;
  auto rank = [&](const webrtc::VideoCaptureCapability &cap) {
    return capability_rank(cap.width, std::abs(cap.height), cap.maxFPS, cap.videoType, cap.interlaced,
                           width, height, fps);
  };
  for (int index = 0; index < count; ++index) {
    webrtc::VideoCaptureCapability cap;
    if (info->GetCapability(id, index, cap) < 0 || cap.width <= 0 ||
        cap.height == 0 || cap.height == INT32_MIN) continue;
    if (!found || rank(cap) < rank(chosen)) {
      chosen = cap;
      found = true;
    }
  }
  if (!found)
#endif
  {
    // A device that lists no capabilities takes what was asked.
    if (info->GetBestMatchedCapability(id, wanted, chosen) < 0) chosen = wanted;
  }
  chosen.maxFPS = std::min(chosen.maxFPS > 0 ? chosen.maxFPS : fps, fps);

  auto camera = std::make_unique<yapfast_camera>();
  camera->module = webrtc::VideoCaptureFactory::Create(id);
  if (!camera->module) return nullptr;
  camera->sink = std::make_unique<Sink>(width, height, frame, user);
  camera->module->RegisterCaptureDataCallback(camera->sink.get());
  if (camera->module->StartCapture(chosen) != 0) {
    camera->module->DeRegisterCaptureDataCallback();
    return nullptr;
  }
  return camera.release();
}

/* Stops capturing: no frame arrives once this returns. */
void yapfast_camera_close(struct yapfast_camera *camera) {
  if (!camera) return;
  camera->module->StopCapture();
  camera->module->DeRegisterCaptureDataCallback();
  delete camera;
}

}  // extern "C"
