// SPDX-License-Identifier: GPL-3.0-or-later
// Game state to gains, and the spatial processor, from spotify-radio's controller.h.
#include "spotify_radio.h"
#include "SpatialMix.h"
#include "SpatialParameters.h"
#include "SpatialProcessor.h"
#include <algorithm>
#include <array>
#include <new>

using namespace spotify_radio;
namespace {
constexpr uint32_t maxFrames = 1024;
SpatialParameters parameters() {
    SpatialParameters p;
    // Only the game's slider controls cabin/headphone gain; the programme is
    // normalized to the native stations' measured level first.
    p.interior = 1.f; p.exterior = .55f/.65f;
    p.targetRms = .05f; p.minNormalizationGain = .1f;
    return p;
}
struct Mixer {
    SpatialProcessor dsp{parameters(), 48000.f};
    std::array<short, maxFrames*2> out{};
};
}
extern "C" void *yumi_mixer_create() { return new(std::nothrow) Mixer; }
extern "C" void yumi_mixer_destroy(void *m) { delete static_cast<Mixer*>(m); }
extern "C" void yumi_mixer_reset(void *m) {
    static_cast<Mixer*>(m)->dsp = SpatialProcessor(parameters(), 48000.f);
}
// Renders 48 kHz stereo; `in` may be null for silence. 0 when there is nothing to hear.
extern "C" int32_t yumi_mixer_render(void *m, const sr_state *s, const short *in, float *out, uint32_t frames) {
    auto& self = *static_cast<Mixer*>(m);
    if (!frames || frames > maxFrames) return 0;
    const auto f = s->flags;
    StereoGain gain{};
    if (f & SR_SELECTED) {
        const auto pos = [](sr_vec3 p) { return Position{p.x, p.y, p.z}; };
        gain = spatialGain(pos(s->source), pos(s->listener), pos(s->camera), pos(s->camera_right),
            f & (SR_INTERIOR | SR_HEADPHONES), true, 35.f);
        gain.left *= s->receiver_volume; gain.right *= s->receiver_volume;
    }
    const int32_t mode = ((f & (SR_INTERIOR | SR_HEADPHONES)) ? 1 : 0) | ((f & SR_DIALOGUE) ? 2 : 0) |
        ((f & SR_CINEMATIC) ? 4 : 0);
    self.dsp.setRadioVolume(s->radio_volume);
    if (!self.dsp.render(in, self.out.data(), frames, gain, mode)) return 0;
    std::transform(self.out.begin(), self.out.begin() + frames*2, out, [](short v) { return v / 32768.f; });
    return 1;
}
