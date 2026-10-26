// SPDX-License-Identifier: AGPL-3.0-or-later
// dfx-ref：把上游 DfxDsp（AGPLv3）编成离线参考实现。
//
// 用途只有一个：吃 .fac 预设 + 16-bit PCM WAV，吐出处理后的 WAV，作为
// Rust 端口（crates/dsp）的 golden 对拍基准。它不参与产品运行。

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <cmath>
#include <cstdio>
#include <string>
#include <vector>
#include <string>

#include "DfxDsp.h"
#include "GraphicEq.h"
extern "C" {
#include "c_dsps.h"
#include "c_max.h"
#include "c_aural.h"
#include "c_lex.h"
#include "c_dly1.h"
#include "c_play.h"
#include "c_wid.h"
#include "comSftwr.h"
}

/* 频谱模块是 C++ 编译的（ptutil/DspUtil/spectrum/*.cpp），所以它的头必须
 * 放在 extern "C" 之外，否则链接时找的是 C 名字、库里是 C++ 名字。 */
#include "spectrum.h"
#include "qnt.h"
#include "midi.h"
#include "filt.h"

namespace {

/* Lex 混响的可调参数。负值表示保留上游默认值。 */
struct DlyOptions {
    double delays[8];
    double feedback[8];
    double gain[8];
    double pan_l[8];
    double pan_r[8];
    double wet;
    double dry;
    int stereo;

    DlyOptions() : wet(1.0), dry(0.0), stereo(1) {
        for (int i = 0; i < 8; ++i) {
            delays[i] = -1.0;
            feedback[i] = -1.0;
            gain[i] = -1.0;
            pan_l[i] = -1.0;
            pan_r[i] = -1.0;
        }
    }
};

static size_t parse_csv_doubles(const char *text, double *out, size_t count) {
    size_t used = 0;
    const char *cursor = text;
    while (cursor != nullptr && *cursor != '\0' && used < count) {
        char *end = nullptr;
        out[used] = std::strtod(cursor, &end);
        if (end == cursor) { break; }
        ++used;
        if (*end == ',') {
            cursor = end + 1;
        } else {
            break;
        }
    }
    return used;
}

static void parse_index_values(const char *text, double *out, size_t count) {
    std::string input(text);
    size_t start = 0;
    while (start < input.size()) {
        size_t comma = input.find(',', start);
        if (comma == std::string::npos) {
            comma = input.size();
        }
        std::string piece = input.substr(start, comma - start);
        size_t eq = piece.find('=');
        if (eq != std::string::npos) {
            const long index = std::strtol(piece.substr(0, eq).c_str(), nullptr, 10);
            const double value = std::atof(piece.substr(eq + 1).c_str());
            if (index >= 0 && static_cast<size_t>(index) < count) {
                out[index] = value;
            }
        }
        start = comma + 1;
    }
}

struct PlayOptions {
    bool bypass = false;
    bool aural = true;
    bool lex = true;
    bool wide = true;
    bool bass = false;
    bool headphone = false;
    double aural_drive = 1.76993;
    double aural_odd = 1.5;
    double aural_even = 0.0;
    double lex_roomsize = 1.0;
    double lex_decay = 0.565664;
    double lex_lat6 = 0.5;
    double wide_intensity = 0.354331;
    double bass_b0 = 1.0;
    double bass_b1 = 0.0;
    double bass_b2 = 0.0;
    double bass_a2 = 0.0;
    double max_target = 0.32;
    double wet = 1.0;
    double dry = 0.0;
};

struct LexOptions {
    double roomsize = -1.0;
    double decay = -1.0;
    double lat1 = -1.0;
    double lat3 = -1.0;
    double lat5 = -1.0;
    double lat6 = -1.0;
    double bandwidth = -1.0;
    double damping = -1.0;
    int pre_delay = -1;
    double wet = 1.0;
    double dry = 0.0;
    int stereo = 1;
};

/* 单个模块的离线处理：直接调该模块的公开 API，绕开整条 DFX 链。
 * 这样 Rust 侧移植可以对拍同一模块，而不受其它模块影响。 */
int run_stage(const char *stage,
              const char *in_path,
              const char *out_path,
              double aural_drive,
              double aural_odd,
              double aural_even,
              double aural_wet,
              double aural_dry,
              double wide_intensity,
              int wide_bypass,
              int bands,
              const std::vector<std::pair<int, std::pair<double, double>>> &eq_bands,
              double filter_q,
              const char *spectrum_out_path,
              double spectrum_sensitivity,
              double spectrum_time_constant,
              double spectrum_delay,
              const LexOptions &lexo,
              const DlyOptions &dlyo);

struct Wav {
    uint32_t sample_rate = 0;
    uint16_t channels = 0;
    uint16_t bits_per_sample = 0;
    std::vector<int16_t> samples;
};

uint32_t read_u32(const unsigned char *p) {
    return static_cast<uint32_t>(p[0]) | (static_cast<uint32_t>(p[1]) << 8) |
           (static_cast<uint32_t>(p[2]) << 16) | (static_cast<uint32_t>(p[3]) << 24);
}

uint16_t read_u16(const unsigned char *p) {
    return static_cast<uint16_t>(p[0] | (p[1] << 8));
}

bool load_wav(const char *path, Wav *out, std::string *error) {
    FILE *file = std::fopen(path, "rb");
    if (file == nullptr) {
        *error = std::string("打不开输入文件: ") + path;
        return false;
    }
    std::fseek(file, 0, SEEK_END);
    long size = std::ftell(file);
    std::fseek(file, 0, SEEK_SET);
    if (size <= 12) {
        std::fclose(file);
        *error = "输入文件太短，不是合法 WAV";
        return false;
    }
    std::vector<unsigned char> bytes(static_cast<size_t>(size));
    size_t got = std::fread(bytes.data(), 1, bytes.size(), file);
    std::fclose(file);
    if (got != bytes.size()) {
        *error = "读取输入文件不完整";
        return false;
    }
    if (std::memcmp(bytes.data(), "RIFF", 4) != 0 || std::memcmp(bytes.data() + 8, "WAVE", 4) != 0) {
        *error = "不是 RIFF/WAVE 文件";
        return false;
    }
    size_t pos = 12;
    bool have_fmt = false;
    bool have_data = false;
    while (pos + 8 <= bytes.size()) {
        const char *chunk_id = reinterpret_cast<const char *>(bytes.data() + pos);
        uint32_t chunk_size = read_u32(bytes.data() + pos + 4);
        size_t body = pos + 8;
        if (body + chunk_size > bytes.size()) {
            chunk_size = static_cast<uint32_t>(bytes.size() - body);
        }
        if (std::memcmp(chunk_id, "fmt ", 4) == 0 && chunk_size >= 16) {
            uint16_t format = read_u16(bytes.data() + body);
            out->channels = read_u16(bytes.data() + body + 2);
            out->sample_rate = read_u32(bytes.data() + body + 4);
            out->bits_per_sample = read_u16(bytes.data() + body + 14);
            if (format != 1) {
                *error = "只支持整数 PCM（format=1）";
                return false;
            }
            have_fmt = true;
        } else if (std::memcmp(chunk_id, "data", 4) == 0) {
            have_data = true;
            if (out->bits_per_sample != 16) {
                *error = "只支持 16-bit PCM";
                return false;
            }
            size_t frames = chunk_size / (out->channels * 2u);
            out->samples.resize(frames * out->channels);
            std::memcpy(out->samples.data(), bytes.data() + body, out->samples.size() * 2);
        }
        pos = body + chunk_size + (chunk_size % 2u);
    }
    if (!have_fmt || !have_data) {
        *error = "WAV 缺少 fmt 或 data 块";
        return false;
    }
    return true;
}

bool save_wav(const char *path, const Wav &wav, std::string *error) {
    FILE *file = std::fopen(path, "wb");
    if (file == nullptr) {
        *error = std::string("打不开输出文件: ") + path;
        return false;
    }
    uint32_t data_bytes = static_cast<uint32_t>(wav.samples.size() * 2);
    unsigned char header[44] = {};
    std::memcpy(header, "RIFF", 4);
    uint32_t riff_size = 36 + data_bytes;
    std::memcpy(header + 4, &riff_size, 4);
    std::memcpy(header + 8, "WAVEfmt ", 8);
    uint32_t fmt_size = 16;
    std::memcpy(header + 16, &fmt_size, 4);
    uint16_t format = 1;
    std::memcpy(header + 20, &format, 2);
    std::memcpy(header + 22, &wav.channels, 2);
    std::memcpy(header + 24, &wav.sample_rate, 4);
    uint32_t byte_rate = wav.sample_rate * wav.channels * 2u;
    std::memcpy(header + 28, &byte_rate, 4);
    uint16_t block_align = static_cast<uint16_t>(wav.channels * 2u);
    std::memcpy(header + 32, &block_align, 2);
    uint16_t bits = 16;
    std::memcpy(header + 34, &bits, 2);
    std::memcpy(header + 36, "data", 4);
    std::memcpy(header + 40, &data_bytes, 4);
    bool ok = std::fwrite(header, 1, sizeof(header), file) == sizeof(header);
    if (ok && !wav.samples.empty()) {
        ok = std::fwrite(wav.samples.data(), 2, wav.samples.size(), file) == wav.samples.size();
    }
    std::fclose(file);
    if (!ok) {
        *error = "写输出文件失败";
    }
    return ok;
}

bool save_wav_float(const char *path, const std::vector<float> &samples, uint32_t sample_rate,
                    uint16_t channels, std::string *error) {
    FILE *file = std::fopen(path, "wb");
    if (file == nullptr) {
        *error = std::string("打不开输出文件: ") + path;
        return false;
    }
    uint32_t data_bytes = static_cast<uint32_t>(samples.size() * 4);
    unsigned char header[44] = {};
    std::memcpy(header, "RIFF", 4);
    uint32_t riff_size = 36 + data_bytes;
    std::memcpy(header + 4, &riff_size, 4);
    std::memcpy(header + 8, "WAVEfmt ", 8);
    uint32_t fmt_size = 16;
    std::memcpy(header + 16, &fmt_size, 4);
    uint16_t format = 3; /* IEEE float */
    std::memcpy(header + 20, &format, 2);
    std::memcpy(header + 22, &channels, 2);
    std::memcpy(header + 24, &sample_rate, 4);
    uint32_t byte_rate = sample_rate * channels * 4u;
    std::memcpy(header + 28, &byte_rate, 4);
    uint16_t block_align = static_cast<uint16_t>(channels * 4u);
    std::memcpy(header + 32, &block_align, 2);
    uint16_t bits = 32;
    std::memcpy(header + 34, &bits, 2);
    std::memcpy(header + 36, "data", 4);
    std::memcpy(header + 40, &data_bytes, 4);
    bool ok = std::fwrite(header, 1, sizeof(header), file) == sizeof(header);
    if (ok && !samples.empty()) {
        ok = std::fwrite(samples.data(), 4, samples.size(), file) == samples.size();
    }
    std::fclose(file);
    if (!ok) {
        *error = "写输出文件失败";
    }
    return ok;
}

std::wstring widen(const char *text) {
    std::wstring out;
    for (const char *p = text; p != nullptr && *p != '\0'; ++p) {
        out.push_back(static_cast<wchar_t>(static_cast<unsigned char>(*p)));
    }
    return out;
}

bool starts_with(const char *text, const char *prefix) {
    return std::strncmp(text, prefix, std::strlen(prefix)) == 0;
}

bool parse_effect_name(const std::string &name, DfxDsp::Effect *effect) {
    if (name == "fidelity" || name == "clarity") { *effect = DfxDsp::Fidelity; return true; }
    if (name == "ambience") { *effect = DfxDsp::Ambience; return true; }
    if (name == "surround") { *effect = DfxDsp::Surround; return true; }
    if (name == "dynamic_boost" || name == "boost") { *effect = DfxDsp::DynamicBoost; return true; }
    if (name == "bass") { *effect = DfxDsp::Bass; return true; }
    return false;
}

void usage() {
    std::fprintf(stderr,
        "用法: dfx-ref --in <in.wav> --out <out.wav> [选项]\n"
        "  --preset <path.fac>      加载预设\n"
        "  --rate <hz>              采样率（默认取 WAV 的值）\n"
        "  --channels <n>           声道数（默认取 WAV 的值）\n"
        "  --power on|off           总开关\n"
        "  --eq on|off              EQ 开关\n"
        "  --bands <n>              EQ 段数\n"
        "  --eq-band <i>=<f>:<g>    第 i 段频率 f、增益 g\n"
        "  --effect <name>=<v>      效果值 0..10\n"
        "  --master-gain <db>       主增益\n"
        "  --balance <db>           平衡\n"
        "  --leveling <db>          音量均衡\n"
        "  --filter-q <q>           滤波器 Q 倍数\n"
        "  --normalization <db>     归一化目标（dB）\n"
        "  --save <path.fac>        把当前设置存成预设（不需要 --in/--out）\n"
        "  --preset-name <name>     配合 --save 的预设名\n"
        "  --stage <name>           只跑单个模块（eq/maximizer/aural/wide/lex/dly8/play/spectrum）\n"
        "  --dly-delay i=v,...       Dly8 抽头延迟（样本数），可多次传\n"
        "  --dly-feedback i=v,...    Dly8 反馈系数\n"
        "  --dly-gain i=v,...        Dly8 抽头增益\n"
        "  --dly-pan-l / --dly-pan-r i=v,...  Dly8 左右声像增益\n"
        "  --dly-wet / --dly-dry v   Dly8 干湿比\n"
        "  --dly-mono                按单声道跑\n"
        "  --float                  模块输出写成 32 位浮点 WAV（对拍用，避免 16 位量化）\n");
}

/* 模块级处理：EQ。 */
int run_stage(const char *stage,
              const char *in_path,
              const char *out_path,
              double aural_drive,
              double aural_odd,
              double aural_even,
              double aural_wet,
              double aural_dry,
              double wide_intensity,
              int wide_bypass,
              int bands,
              const std::vector<std::pair<int, std::pair<double, double>>> &eq_bands,
              double filter_q,
              double master_gain_db,
              double balance_db,
              double normalization_db,
              double leveling,
              double target_level,
              double maxi_wet,
              double maxi_dry,
              const char *spectrum_out_path,
              double spectrum_sensitivity,
              double spectrum_time_constant,
              double spectrum_delay,
              const LexOptions &lexo,
              const DlyOptions &dlyo,
              const PlayOptions &playo,
              bool out_float) {
    const bool spectrum_stage = std::strcmp(stage, "spectrum") == 0;
    if (in_path == nullptr || (out_path == nullptr && !spectrum_stage)) {
        usage();
        return 2;
    }
    if (std::strcmp(stage, "eq") != 0 && std::strcmp(stage, "maximizer") != 0 &&
        std::strcmp(stage, "aural") != 0 && std::strcmp(stage, "wide") != 0 &&
        std::strcmp(stage, "lex") != 0 && std::strcmp(stage, "dly8") != 0 &&
        std::strcmp(stage, "play") != 0 && std::strcmp(stage, "spectrum") != 0) {
        std::fprintf(stderr, "未知模块: %s（目前有 eq、maximizer、aural、wide、lex、dly8）\n", stage);
        return 2;
    }

    Wav wav;
    std::string error;
    if (!load_wav(in_path, &wav, &error)) {
        std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
        return 1;
    }

    if (std::strcmp(stage, "aural") == 0) {
        std::vector<unsigned char> params(sizeof(struct dspAuralStructType) + 64, 0);
        struct dspAuralStructType *s = reinterpret_cast<struct dspAuralStructType *>(params.data());
        if (dspsAuralInit(reinterpret_cast<float *>(s), nullptr, 0, nullptr,
                          DSPS_INIT_PARAMS | DSPS_INIT_MEMORY,
                          static_cast<float>(wav.sample_rate)) != OKAY) {
            std::fprintf(stderr, "dfx-ref: dspsAuralInit 失败\n");
            return 1;
        }
        s->stereo_in_flag = 1;
        s->wet_gain = static_cast<float>(aural_wet);
        s->dry_gain = static_cast<float>(aural_dry);
        if (aural_drive >= 0.0) { s->aural_drive = static_cast<float>(aural_drive); }
        if (aural_odd >= 0.0) { s->aural_odd = static_cast<float>(aural_odd); }
        if (aural_even >= 0.0) { s->aural_even = static_cast<float>(aural_even); }

        const size_t frames = wav.samples.size() / wav.channels;
        std::vector<float> data(frames * wav.channels);
        for (size_t i = 0; i < data.size(); ++i) {
            data[i] = static_cast<float>(wav.samples[i]) * (1.0f / 32768.0f);
        }
        const int window = 256;
        for (size_t offset = 0; offset < frames; offset += window) {
            const int count = static_cast<int>(std::min<size_t>(window, frames - offset));
            dspsAuralProcess32(reinterpret_cast<int32_t *>(data.data() + offset * wav.channels), count,
                               reinterpret_cast<float *>(s), nullptr, nullptr, nullptr,
                               COM_32_BIT_FLOAT_SAMPLES);
        }
        if (out_float) {
            if (!save_wav_float(out_path, data, wav.sample_rate, wav.channels, &error)) {
                std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
                return 1;
            }
            std::printf("dfx-ref: stage=aural frames=%zu level gain=%.9f a1=%.9f a0=%.9f\n",
                        frames, s->gain, s->a1, s->a0);
            return 0;
        }
        for (size_t i = 0; i < data.size(); ++i) {
            float value = data[i];
            if (!(value == value)) { value = 0.0f; }
            if (value > 1.0f) { value = 1.0f; }
            if (value < -1.0f) { value = -1.0f; }
            wav.samples[i] = static_cast<int16_t>(std::lround(value * 32767.0f));
        }
        if (!save_wav(out_path, wav, &error)) {
            std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
            return 1;
        }
        std::printf("dfx-ref: stage=aural frames=%zu\n", frames);
        return 0;
    }

    if (std::strcmp(stage, "wide") == 0) {
        std::vector<unsigned char> params(sizeof(struct dspWideStructType) + 64, 0);
        std::vector<float> memory(DSPS_SOFT_MEM_WIDE_LENGTH, 0.0f);
        struct dspWideStructType *s = reinterpret_cast<struct dspWideStructType *>(params.data());
        if (dspsWideInit(reinterpret_cast<float *>(s), memory.data(), 0, nullptr,
                         DSPS_INIT_PARAMS | DSPS_INIT_MEMORY,
                         static_cast<float>(wav.sample_rate)) != OKAY) {
            std::fprintf(stderr, "dfx-ref: dspsWideInit 失败\n");
            return 1;
        }
        s->stereo_in_flag = 1;
        if (wide_intensity >= 0.0) { s->intensity = static_cast<float>(wide_intensity); }
        s->bypass_flag = wide_bypass;

        const size_t frames = wav.samples.size() / wav.channels;
        std::vector<float> data(frames * wav.channels);
        for (size_t i = 0; i < data.size(); ++i) {
            data[i] = static_cast<float>(wav.samples[i]) * (1.0f / 32768.0f);
        }
        const int window = 256;
        for (size_t offset = 0; offset < frames; offset += window) {
            const int count = static_cast<int>(std::min<size_t>(window, frames - offset));
            dspsWideProcess32(reinterpret_cast<int32_t *>(data.data() + offset * wav.channels), count,
                              reinterpret_cast<float *>(s), nullptr, nullptr, nullptr,
                              COM_32_BIT_FLOAT_SAMPLES);
        }
        if (out_float) {
            if (!save_wav_float(out_path, data, wav.sample_rate, wav.channels, &error)) {
                std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
                return 1;
            }
            std::printf("dfx-ref: stage=wide frames=%zu intensity=%.9f bypass=%d\n",
                        frames, s->intensity, s->bypass_flag);
            return 0;
        }
        for (size_t i = 0; i < data.size(); ++i) {
            float value = data[i];
            if (!(value == value)) { value = 0.0f; }
            if (value > 1.0f) { value = 1.0f; }
            if (value < -1.0f) { value = -1.0f; }
            wav.samples[i] = static_cast<int16_t>(std::lround(value * 32767.0f));
        }
        if (!save_wav(out_path, wav, &error)) {
            std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
            return 1;
        }
        std::printf("dfx-ref: stage=wide frames=%zu\n", frames);
        return 0;
    }

    if (std::strcmp(stage, "dly8") == 0) {
        // 参数区按 c_dly1.h 的 float 字偏移布局（没有结构体定义，直接用字下标）。
        std::vector<float> params(256, 0.0f);
        std::vector<float> memory(DSPS_SOFT_MEM_DELAY_LENGTH, 0.0f);
        std::vector<unsigned char> state(256, 0);
        const float rate = static_cast<float>(wav.sample_rate);
        if (dspsDly8Init(params.data(), memory.data(), DSPS_SOFT_MEM_DELAY_LENGTH,
                         reinterpret_cast<float *>(state.data()),
                         DSPS_INIT_PARAMS | DSPS_INIT_MEMORY, rate) != OKAY) {
            std::fprintf(stderr, "dfx-ref: dspsDly8Init 失败\n");
            return 1;
        }
        int32_t *params_int = reinterpret_cast<int32_t *>(params.data());
        for (int element = 0; element < 8; ++element) {
            if (dlyo.delays[element] >= 0.0) {
                params_int[20 + element] = static_cast<int32_t>(dlyo.delays[element]);
            }
            if (dlyo.feedback[element] >= 0.0) {
                params[36 + element] = static_cast<float>(dlyo.feedback[element]);
            }
            if (dlyo.pan_l[element] >= 0.0) {
                params[52 + element] = static_cast<float>(dlyo.pan_l[element]);
            }
            if (dlyo.pan_r[element] >= 0.0) {
                params[68 + element] = static_cast<float>(dlyo.pan_r[element]);
            }
            if (dlyo.gain[element] >= 0.0) {
                params[84 + element] = static_cast<float>(dlyo.gain[element]);
            }
        }
        params[4] = static_cast<float>(dlyo.stereo);
        params[10] = static_cast<float>(dlyo.dry);
        params[11] = static_cast<float>(dlyo.wet);

        const size_t frames = wav.samples.size() / wav.channels;
        std::vector<float> data(frames * wav.channels);
        for (size_t i = 0; i < data.size(); ++i) {
            data[i] = static_cast<float>(wav.samples[i]) * (1.0f / 32768.0f);
        }
        const int window = 256;
        for (size_t offset = 0; offset < frames; offset += window) {
            const int count = static_cast<int>(std::min<size_t>(window, frames - offset));
            dspsDly8Process32(reinterpret_cast<int32_t *>(data.data() + offset * wav.channels), count,
                              params.data(), memory.data(), reinterpret_cast<float *>(state.data()),
                              nullptr, COM_32_BIT_FLOAT_SAMPLES);
        }
        if (out_float) {
            for (size_t i = 0; i < data.size(); ++i) {
                if (!(data[i] == data[i])) { data[i] = 0.0f; }
            }
            if (!save_wav_float(out_path, data, wav.sample_rate, wav.channels, &error)) {
                std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
                return 1;
            }
            std::printf("dfx-ref: stage=dly8 frames=%zu line_len=%d\n",
                        frames, (int)(DSPS_SOFT_MEM_DELAY_LENGTH / 8));
            return 0;
        }
        for (size_t i = 0; i < data.size(); ++i) {
            float value = data[i];
            if (!(value == value)) { value = 0.0f; }
            if (value > 1.0f) { value = 1.0f; }
            if (value < -1.0f) { value = -1.0f; }
            wav.samples[i] = static_cast<int16_t>(std::lround(value * 32767.0f));
        }
        if (!save_wav(out_path, wav, &error)) {
            std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
            return 1;
        }
        std::printf("dfx-ref: stage=dly8 frames=%zu\n", frames);
        return 0;
    }

    if (std::strcmp(stage, "spectrum") == 0) {
        // 频谱只吃音频、不改变信号：逐块喂 spectrumProcess，把每次刷新后的
        // band_values 落成文本，供 Rust 侧逐块对拍。
        PT_HANDLE *spectrum = nullptr;
        const float delay_secs = 0.0f;
        const float refresh_secs = 0.040f;
        if (spectrumNew(&spectrum, 10, delay_secs, refresh_secs, nullptr, 0) != OKAY) {
            std::fprintf(stderr, "spectrumNew 失败\n");
            return 1;
        }
        // 频谱参数必须在「最后一次 reset」之后设，否则会被打回默认：
        //   - spectrumProcess 检测到采样率变化会 spectrumReset()，
        //   - spectrumSetDelay()/spectrumSetSensitivity() 内部也会 reset，
        // 而 reset 会把时间常数打回默认 10 秒。所以顺序是：
        // 先用 0 个样本空跑一次对齐采样率（会顺带存一次全零，无害），
        // 再设 delay / sensitivity，然后显式 reset 把显示缓冲清干净，
        // 最后设时间常数（之后不再有 reset）。
        {
            float dummy[2] = {0.0f, 0.0f};
            if (spectrumProcess(spectrum, dummy, 0, 2, static_cast<float>(wav.sample_rate), 1) != OKAY) {
                std::fprintf(stderr, "spectrumProcess（参数对齐）失败\n");
                return 1;
            }
        }
        if (spectrum_delay >= 0.0 &&
            spectrumSetDelay(spectrum, static_cast<float>(spectrum_delay)) != OKAY) {
            std::fprintf(stderr, "spectrumSetDelay 失败\n");
            return 1;
        }
        if (spectrum_sensitivity >= 0.0 &&
            spectrumSetSensitivity(spectrum, static_cast<float>(spectrum_sensitivity)) != OKAY) {
            std::fprintf(stderr, "spectrumSetSensitivity 失败\n");
            return 1;
        }
        if (spectrumReset(spectrum) != OKAY) {
            std::fprintf(stderr, "spectrumReset 失败\n");
            return 1;
        }
        if (spectrum_time_constant > 0.0 &&
            spectrumSetTimeConstant(spectrum, static_cast<float>(spectrum_time_constant)) != OKAY) {
            std::fprintf(stderr, "spectrumSetTimeConstant 失败\n");
            return 1;
        }

        std::FILE *dump = std::fopen(spectrum_out_path, "w");
        if (dump == nullptr) {
            std::fprintf(stderr, "无法写入 %s\n", spectrum_out_path);
            return 1;
        }

        const size_t block = 256;
        std::vector<unsigned char> raw(sizeof(float) * block * 2, 0);
        float *data = reinterpret_cast<float *>(raw.data());
        size_t offset = 0;
        size_t blocks = 0;
        while (offset < wav.samples.size()) {
            const size_t count = std::min(block, (wav.samples.size() - offset) / wav.channels);
            for (size_t i = 0; i < count * wav.channels; i++) {
                data[i] = static_cast<float>(wav.samples[offset + i]) * (1.0f / 32768.0f);
            }
            if (spectrumProcess(spectrum, data, static_cast<int>(count),
                                static_cast<int>(wav.channels),
                                static_cast<float>(wav.sample_rate), 1) != OKAY) {
                std::fprintf(stderr, "spectrumProcess 失败\n");
                return 1;
            }
            float values[10] = {0.0f};
            spectrumGetBandValues(spectrum, values, 10);
            std::fprintf(dump, "%zu", blocks);
            for (int band = 0; band < 10; band++) {
                std::fprintf(dump, ",%.9g", static_cast<double>(values[band]));
            }
            std::fprintf(dump, "\n");
            offset += count * wav.channels;
            blocks++;
        }
        std::fclose(dump);
        std::printf("dfx-ref: stage=spectrum frames=%zu blocks=%zu out=%s\n",
                    wav.samples.size() / wav.channels, blocks, spectrum_out_path);
        return 0;
    }

    if (std::strcmp(stage, "play") == 0) {
        // 五块子模块参数区依次排布（每块 2 * DSPS_MAX_NUM_PARAMS 个 float），
        // Play 自己的字段覆盖在第一块上（c_play.h 的 DSP_PLAY_* 字偏移）。
        const size_t block = 2 * DSPS_MAX_NUM_PARAMS;
        std::vector<float> params(5 * block, 0.0f);
        std::vector<float> memory(DSPS_SOFT_MEM_PLAY_LENGTH + 1024, 0.0f);
        std::vector<float> state(5 * DSPS_NUM_STATE_VARS + 64, 0.0f);
        const float rate = static_cast<float>(wav.sample_rate);

        int32_t *flags = reinterpret_cast<int32_t *>(params.data());
        flags[DSP_PLAY_STEREO_MODE_INDEX] = 1;
        if (dspsPlayInit(params.data(), memory.data(), static_cast<int>(memory.size()),
                         state.data(), DSPS_INIT_PARAMS | DSPS_INIT_MEMORY, rate) != OKAY) {
            std::fprintf(stderr, "dfx-ref: dspsPlayInit 失败\n");
            return 1;
        }

        struct dspPlayStructType *s = reinterpret_cast<struct dspPlayStructType *>(params.data());
        s->bypass_on = playo.bypass ? 1L : 0L;
        s->activator_on = playo.aural ? 1L : 0L;
        s->ambience_on = playo.lex ? 1L : 0L;
        s->widener_on = playo.wide ? 1L : 0L;
        s->bassboost_on = playo.bass ? 1L : 0L;
        s->headphone_on = playo.headphone ? 1L : 0L;
        s->b0 = static_cast<float>(playo.bass_b0);
        s->b1 = static_cast<float>(playo.bass_b1);
        s->b2 = static_cast<float>(playo.bass_b2);
        s->a2 = static_cast<float>(playo.bass_a2);

        // 每块参数区的公共字段：立体声标志在第 4 个字，dry/wet 在第 10/11 个字。
        for (size_t index = 0; index < 5; ++index) {
            float *sub = params.data() + index * block;
            reinterpret_cast<int32_t *>(sub)[DSP_PLAY_STEREO_MODE_INDEX] = 1;
            sub[10] = static_cast<float>(playo.dry);
            sub[11] = static_cast<float>(playo.wet);
        }

        // Aural（fidelity）
        {
            struct dspAuralStructType *a = reinterpret_cast<struct dspAuralStructType *>(params.data());
            a->aural_drive = static_cast<float>(playo.aural_drive);
            a->aural_odd = static_cast<float>(playo.aural_odd);
            a->aural_even = static_cast<float>(playo.aural_even);
        }
        // Lex（ambience）
        {
            struct dspLexStructType *l = reinterpret_cast<struct dspLexStructType *>(params.data() + block);
            l->roomsize = static_cast<float>(playo.lex_roomsize);
            l->decay = static_cast<float>(playo.lex_decay);
            l->lat6_coeff = static_cast<float>(playo.lex_lat6);

            // Lex 的环形缓冲布局依赖 roomsize，改完必须重建（单独 stage lex 时也是两步）。
            float *lex_params = params.data() + block;
            float *lex_memory = memory.data() + DSPS_SOFT_MEM_AURAL_ENHANCER_LENGTH;
            float *lex_state = state.data() + DSPS_NUM_STATE_VARS;
            dspsLexReverbInit(lex_params, lex_memory, DSPS_SOFT_MEM_LEX_LENGTH,
                              lex_state, DSPS_RE_INIT_MEMORY, wav.sample_rate);
        }
        // Wide（surround）
        {
            struct dspWideStructType *w = reinterpret_cast<struct dspWideStructType *>(params.data() + 2 * block);
            w->intensity = static_cast<float>(playo.wide_intensity);
        }
        // Dly8（耳机）
        {
            float *d = params.data() + 3 * block;
            reinterpret_cast<int32_t *>(d)[DSP_PLAY_STEREO_MODE_INDEX] = 1;
            d[10] = 0.5f;
            d[11] = 0.5f;
        }
        // Maximizer（dynamic boost）
        {
            struct dspMaxiStructType *m = reinterpret_cast<struct dspMaxiStructType *>(params.data() + 4 * block);
            m->target_level = static_cast<float>(playo.max_target);
            m->wet_gain = 1.0f;
            m->dry_gain = 0.0f;
        }

        const size_t frames = wav.samples.size() / wav.channels;
        std::vector<float> data(frames * wav.channels);
        for (size_t i = 0; i < data.size(); ++i) {
            data[i] = static_cast<float>(wav.samples[i]) * (1.0f / 32768.0f);
        }
        const int window = 256;
        for (size_t offset = 0; offset < frames; offset += window) {
            const int count = static_cast<int>(std::min<size_t>(window, frames - offset));
            dspsPlayProcess32(reinterpret_cast<int32_t *>(data.data() + offset * wav.channels), count,
                              params.data(), memory.data(), state.data(), nullptr,
                              COM_32_BIT_FLOAT_SAMPLES);
        }
        if (out_float) {
            for (size_t i = 0; i < data.size(); ++i) {
                if (!(data[i] == data[i])) { data[i] = 0.0f; }
            }
            if (!save_wav_float(out_path, data, wav.sample_rate, wav.channels, &error)) {
                std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
                return 1;
            }
            std::printf("dfx-ref: stage=play frames=%zu target=%.4f\n", frames, playo.max_target);
            return 0;
        }
        for (size_t i = 0; i < data.size(); ++i) {
            float value = data[i];
            if (!(value == value)) { value = 0.0f; }
            if (value > 1.0f) { value = 1.0f; }
            if (value < -1.0f) { value = -1.0f; }
            wav.samples[i] = static_cast<int16_t>(std::lround(value * 32767.0f));
        }
        if (!save_wav(out_path, wav, &error)) {
            std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
            return 1;
        }
        std::printf("dfx-ref: stage=play frames=%zu\n", frames);
        return 0;
    }

    if (std::strcmp(stage, "lex") == 0) {
        std::vector<unsigned char> params(sizeof(struct dspLexStructType) + 64, 0);
        std::vector<float> memory(DSPS_SOFT_MEM_LEX_LENGTH, 0.0f);
        struct dspLexStructType *s = reinterpret_cast<struct dspLexStructType *>(params.data());
        const float rate = static_cast<float>(wav.sample_rate);
        if (dspsLexReverbInit(reinterpret_cast<float *>(s), memory.data(), DSPS_SOFT_MEM_LEX_LENGTH,
                              nullptr, DSPS_INIT_PARAMS | DSPS_INIT_MEMORY, rate) != OKAY) {
            std::fprintf(stderr, "dfx-ref: dspsLexReverbInit 失败\n");
            return 1;
        }
        if (lexo.roomsize >= 0.0) { s->roomsize = static_cast<float>(lexo.roomsize); }
        if (lexo.decay >= 0.0) { s->decay = static_cast<float>(lexo.decay); }
        if (lexo.lat1 >= 0.0) { s->lat1_coeff = static_cast<float>(lexo.lat1); }
        if (lexo.lat3 >= 0.0) { s->lat3_coeff = static_cast<float>(lexo.lat3); }
        if (lexo.lat5 >= 0.0) { s->lat5_coeff = static_cast<float>(lexo.lat5); }
        if (lexo.lat6 >= 0.0) { s->lat6_coeff = static_cast<float>(lexo.lat6); }
        if (lexo.bandwidth >= 0.0) {
            s->bandwidth = static_cast<float>(lexo.bandwidth);
            s->one_minus_bandwidth = 1.0f - s->bandwidth;
        }
        if (lexo.damping >= 0.0) {
            s->damping = static_cast<float>(lexo.damping);
            s->one_minus_damping = 1.0f - s->damping;
        }
        if (lexo.pre_delay > 0) { s->pre_delay = static_cast<uint32_t>(lexo.pre_delay); }
        s->stereo_in_flag = lexo.stereo;
        s->wet_gain = static_cast<float>(lexo.wet);
        s->dry_gain = static_cast<float>(lexo.dry);
        // 房间大小决定缓冲布局，改完必须重算指针（不清内存）。
        if (dspsLexReverbInit(reinterpret_cast<float *>(s), memory.data(), DSPS_SOFT_MEM_LEX_LENGTH,
                              nullptr, DSPS_RE_INIT_MEMORY, rate) != OKAY) {
            std::fprintf(stderr, "dfx-ref: dspsLexReverbInit(RE_INIT) 失败\n");
            return 1;
        }

        const size_t frames = wav.samples.size() / wav.channels;
        std::vector<float> data(frames * wav.channels);
        for (size_t i = 0; i < data.size(); ++i) {
            data[i] = static_cast<float>(wav.samples[i]) * (1.0f / 32768.0f);
        }
        const int window = 256;
        for (size_t offset = 0; offset < frames; offset += window) {
            const int count = static_cast<int>(std::min<size_t>(window, frames - offset));
            dspsLexReverbProcess32(reinterpret_cast<int32_t *>(data.data() + offset * wav.channels),
                                   count, reinterpret_cast<float *>(s), memory.data(), nullptr,
                                   nullptr, COM_32_BIT_FLOAT_SAMPLES);
        }
        if (out_float) {
            for (size_t i = 0; i < data.size(); ++i) {
                if (!(data[i] == data[i])) { data[i] = 0.0f; }
            }
            if (!save_wav_float(out_path, data, wav.sample_rate, wav.channels, &error)) {
                std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
                return 1;
            }
            std::printf("dfx-ref: stage=lex frames=%zu roomsize=%.9f decay=%.9f master=%u\n",
                        frames, s->roomsize, s->decay, s->MasterLen);
            return 0;
        }
        for (size_t i = 0; i < data.size(); ++i) {
            float value = data[i];
            if (!(value == value)) { value = 0.0f; }
            if (value > 1.0f) { value = 1.0f; }
            if (value < -1.0f) { value = -1.0f; }
            wav.samples[i] = static_cast<int16_t>(std::lround(value * 32767.0f));
        }
        if (!save_wav(out_path, wav, &error)) {
            std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
            return 1;
        }
        std::printf("dfx-ref: stage=lex frames=%zu\n", frames);
        return 0;
    }

    if (std::strcmp(stage, "maximizer") == 0) {
        std::vector<unsigned char> params(sizeof(struct dspMaxiStructType) + 256, 0);
        struct dspMaxiStructType *s = reinterpret_cast<struct dspMaxiStructType *>(params.data());
        if (dspsMaximizerInit(reinterpret_cast<float *>(s), nullptr, 0, nullptr,
                              DSPS_INIT_PARAMS | DSPS_INIT_MEMORY,
                              static_cast<float>(wav.sample_rate)) != OKAY) {
            std::fprintf(stderr, "dfx-ref: dspsMaximizerInit 失败\n");
            return 1;
        }
        s->stereo_in_flag = 1;
        s->wet_gain = static_cast<float>(maxi_wet);
        s->dry_gain = static_cast<float>(maxi_dry);
        s->master_gain = 1.0f;
        if (target_level > 0.0) {
            s->target_level = static_cast<float>(target_level);
        }

        const size_t frames = wav.samples.size() / wav.channels;
        std::vector<float> data(frames * wav.channels);
        for (size_t i = 0; i < data.size(); ++i) {
            data[i] = static_cast<float>(wav.samples[i]) * (1.0f / 32768.0f);
        }
        const int window = 256;
        for (size_t offset = 0; offset < frames; offset += window) {
            const int count = static_cast<int>(std::min<size_t>(window, frames - offset));
            dspsMaximizerProcess32(reinterpret_cast<int32_t *>(data.data() + offset * wav.channels), count,
                                   reinterpret_cast<float *>(s), nullptr, nullptr, nullptr,
                                   COM_32_BIT_FLOAT_SAMPLES);
        }

        if (out_float) {
            if (!save_wav_float(out_path, data, wav.sample_rate, wav.channels, &error)) {
                std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
                return 1;
            }
            std::printf("dfx-ref: stage=maximizer target=%.4f frames=%zu level=%.9f gain_boost=%.9f env_l=%.9f\n", s->target_level, frames, s->level, s->gain_boost, s->env_l);
            return 0;
        }
        for (size_t i = 0; i < data.size(); ++i) {
            float value = data[i];
            if (!(value == value)) { value = 0.0f; }
            if (value > 1.0f) { value = 1.0f; }
            if (value < -1.0f) { value = -1.0f; }
            wav.samples[i] = static_cast<int16_t>(std::lround(value * 32767.0f));
        }
        if (!save_wav(out_path, wav, &error)) {
            std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
            return 1;
        }
        std::printf("dfx-ref: stage=maximizer target=%.4f frames=%zu\n", s->target_level, frames);
        return 0;
    }

    const int num_bands = bands > 0 ? bands : 10;
    PT_HANDLE *eq = nullptr;
    if (GraphicEqNew(&eq, num_bands, 0, nullptr) != OKAY) {
        std::fprintf(stderr, "dfx-ref: GraphicEqNew 失败\n");
        return 1;
    }
    GraphicEqSetFilterQ(eq, static_cast<float>(filter_q));
    GraphicEqSetMasterGain(eq, static_cast<float>(master_gain_db));
    GraphicEqSetBalance(eq, static_cast<float>(balance_db));
    GraphicEqSetNormalization(eq, static_cast<float>(normalization_db));
    GraphicEqSetVolumeLeveling(eq, static_cast<float>(leveling));
    for (const auto &entry : eq_bands) {
        /* GraphicEq 的段号是 1 基的（见 GraphicEqSet.cpp 的 i_section_num = i_band_num - 1）。 */
        const int band_number = entry.first + 1;
        if (GraphicEqSetBandFreq(eq, band_number, entry.second.first) != OKAY) {
            std::fprintf(stderr, "dfx-ref: 设置第 %d 段频率失败\n", band_number);
            GraphicEqFreeUp(&eq);
            return 1;
        }
        if (GraphicEqSetBandBoostCut(eq, band_number, entry.second.second) != OKAY) {
            std::fprintf(stderr, "dfx-ref: 设置第 %d 段增益失败\n", band_number);
            GraphicEqFreeUp(&eq);
            return 1;
        }
    }
    /* 注意：不要再调 GraphicEqReCalcAllBandCoeffs()。它会用「频响数组」重算所有段，
       而 GraphicEqSetBandBoostCut 只写 sos 段、不写该数组，等于把刚设好的增益抹成 0。 */

    const size_t frames = wav.samples.size() / wav.channels;
    std::vector<float> in(frames * wav.channels);
    std::vector<float> out(frames * wav.channels);
    const float scale = 1.0f / 32768.0f;
    for (size_t i = 0; i < in.size(); ++i) {
        in[i] = static_cast<float>(wav.samples[i]) * scale;
    }
    if (GraphicEqProcess(eq, in.data(), out.data(), static_cast<int>(frames),
                         wav.channels, static_cast<float>(wav.sample_rate)) != OKAY) {
        std::fprintf(stderr, "dfx-ref: GraphicEqProcess 失败\n");
        GraphicEqFreeUp(&eq);
        return 1;
    }
    GraphicEqFreeUp(&eq);

    if (out_float) {
        for (size_t i = 0; i < out.size(); ++i) {
            if (!(out[i] == out[i])) { out[i] = 0.0f; }
        }
        if (!save_wav_float(out_path, out, wav.sample_rate, wav.channels, &error)) {
            std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
            return 1;
        }
        std::printf("dfx-ref: stage=eq bands=%d frames=%zu float\n", num_bands, frames);
        return 0;
    }
    for (size_t i = 0; i < out.size(); ++i) {
        float value = out[i];
        if (!(value == value)) { value = 0.0f; }
        if (value > 1.0f) { value = 1.0f; }
        if (value < -1.0f) { value = -1.0f; }
        wav.samples[i] = static_cast<int16_t>(std::lround(value * 32767.0f));
    }
    if (!save_wav(out_path, wav, &error)) {
        std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
        return 1;
    }
    std::printf("dfx-ref: stage=eq bands=%d frames=%zu\n", num_bands, frames);
    return 0;
}

}  // namespace


/* Dump the five static quantizer tables (dfxpQnt.cpp 的 MIDI→DSP 映射表). */
static int run_dump_qnt(const char *path)
{
    struct table_def {
        const char *name;
        double out_min;
        double out_max;
        int response;
    };
    const table_def defs[] = {
        {"fidelity", (double)DSP_AURAL_DRIVE_MIN_VALUE,
         (double)DSP_AURAL_DRIVE_MAX_VALUE * (double)PLY_FIDELITY_INTENSITY_MAX_SCALE, QNT_RESPONSE_LINEAR},
        {"ambience", (double)PLY_DECAY_MIN_VALUE, (double)PLY_DECAY_MAX_VALUE, QNT_RESPONSE_EXP},
        {"dynamic_boost", (double)DSP_MAXIMIZE_GAIN_BOOST_MIN_VALUE,
         (double)DSP_MAXIMIZE_GAIN_BOOST_MAX_VALUE, QNT_RESPONSE_MAXI_BOOST_DSP},
        {"spaciousness", (double)DSP_WID_INTENSITY_MIN_VALUE,
         (double)DSP_WID_INTENSITY_MAX_VALUE * (double)PLY_WIDENER_BOOST_MAX_SCALE, QNT_RESPONSE_LINEAR},
        {"room_size", (double)DSP_LEX_ROOM_SIZE_MIN_VALUE, (double)DSP_LEX_ROOM_SIZE_MAX_VALUE,
         QNT_RESPONSE_LINEAR},
    };

    FILE *out = std::fopen(path, "w");
    if (out == nullptr) {
        std::fprintf(stderr, "dfx-ref: cannot open %s\n", path);
        return 2;
    }

    for (const table_def &def : defs) {
        PT_HANDLE *handle = nullptr;
        int rc = qntIToRInit(&handle, nullptr, MIDI_MIN_VALUE, MIDI_MAX_VALUE,
                             (realtype)def.out_min, (realtype)def.out_max, IS_FALSE, 0, IS_FALSE,
                             IS_FALSE, (realtype)0.0, def.response);
        if (rc != OKAY || handle == nullptr) {
            std::fprintf(stderr, "dfx-ref: qntIToRInit failed for %s (rc=%d)\n", def.name, rc);
            std::fclose(out);
            return 3;
        }
        for (int midi = MIDI_MIN_VALUE; midi <= MIDI_MAX_VALUE; midi++) {
            realtype value = 0.0f;
            if (qntIToRCalc(handle, midi, &value) != OKAY) {
                std::fprintf(stderr, "dfx-ref: qntIToRCalc failed for %s at %d\n", def.name, midi);
                std::fclose(out);
                return 4;
            }
            std::fprintf(out, "%s,%d,%.9g\n", def.name, midi, (double)value);
        }
    }

    std::fclose(out);
    std::printf("dfx-ref: dumped 5 quantizer tables to %s\n", path);
    return 0;
}


/* Dump the bass-boost boost/cut table (qntIToBoostCutInit + filtCalcParametric). */
static int run_dump_bass(const char *path, int samp_freq)
{
    PT_HANDLE *handle = nullptr;
    int rc = qntIToBoostCutInit(&handle, nullptr, MIDI_MIN_VALUE, MIDI_MAX_VALUE,
                                DSP_PLY_BASSBOOST_MIN_VALUE, DSP_PLY_BASSBOOST_MAX_VALUE,
                                DSP_PLY_BASSBOOST_CENTER_FREQ, (realtype)samp_freq,
                                DSP_PLY_BASSBOOST_Q, FILT_BOOST_CUT);
    if (rc != OKAY || handle == nullptr) {
        std::fprintf(stderr, "dfx-ref: qntIToBoostCutInit failed (rc=%d)\n", rc);
        return 3;
    }

    FILE *out = std::fopen(path, "w");
    if (out == nullptr) {
        std::fprintf(stderr, "dfx-ref: cannot open %s\n", path);
        return 2;
    }

    for (int midi = MIDI_MIN_VALUE; midi <= MIDI_MAX_VALUE; midi++) {
        struct filt2ndOrderBoostCutShelfFilterType filter;
        std::memset(&filter, 0, sizeof(filter));
        if (qntIToBoostCutCalc(handle, midi, &filter) != OKAY) {
            std::fprintf(stderr, "dfx-ref: qntIToBoostCutCalc failed at %d\n", midi);
            std::fclose(out);
            return 4;
        }
        std::fprintf(out, "%d,%.9g,%.9g,%.9g,%.9g,%.9g,%d\n", midi, (double)filter.b0,
                     (double)filter.b1, (double)filter.b2, (double)filter.a1,
                     (double)filter.a2, (int)filter.section_on_flag);
    }

    std::fclose(out);
    std::printf("dfx-ref: dumped bass boost table (%d Hz) to %s\n", samp_freq, path);
    return 0;
}

int main(int argc, char **argv) {
    const char *in_path = nullptr;
    const char *out_path = nullptr;
    const char *preset_path = nullptr;
    const char *save_path = nullptr;
    const char *stage = nullptr;
    const char *dump_qnt_path = nullptr;
    const char *dump_bass_path = nullptr;
    LexOptions lexo;
    DlyOptions dlyo;
    PlayOptions playo;
    bool out_float = false;
    const char *preset_name = "parity";
    int rate = 0;
    int channels = 0;
    int power = 1;
    int eq_on = 1;
    int bands = 0;
    double master_gain = 0.0;
    double balance = 0.0;
    double leveling = 0.0;
    double target_level = 0.0;
    double maxi_wet = 1.0;
    double maxi_dry = 0.0;
    double filter_q = 1.0;
    double normalization = 0.0;
    double aural_drive = -1.0;
    std::string spectrum_out;
    double spectrum_sensitivity = -1.0;
    double spectrum_time_constant = -1.0;
    double spectrum_delay = -1.0;
    double aural_odd = -1.0;
    double aural_even = -1.0;
    double aural_wet = 1.0;
    double aural_dry = 0.0;
    double wide_intensity = -1.0;
    int wide_bypass = 0;
    std::vector<std::pair<DfxDsp::Effect, double>> effects;
    std::vector<std::pair<int, std::pair<double, double>>> eq_bands;

    for (int i = 1; i < argc; ++i) {
        const char *arg = argv[i];
        if (starts_with(arg, "--in")) { in_path = argv[++i]; }
        else if (starts_with(arg, "--out")) { out_path = argv[++i]; }
        else if (std::strcmp(arg, "--preset") == 0) { preset_path = argv[++i]; }
        else if (std::strcmp(arg, "--preset-name") == 0) { preset_name = argv[++i]; }
        else if (starts_with(arg, "--rate")) { rate = std::atoi(argv[++i]); }
        else if (starts_with(arg, "--channels")) { channels = std::atoi(argv[++i]); }
        else if (starts_with(arg, "--power")) { power = std::strcmp(argv[++i], "off") == 0 ? 0 : 1; }
        else if (std::strcmp(arg, "--eq") == 0) { eq_on = std::strcmp(argv[++i], "off") == 0 ? 0 : 1; }
        else if (starts_with(arg, "--bands")) { bands = std::atoi(argv[++i]); }
        else if (starts_with(arg, "--master-gain")) { master_gain = std::atof(argv[++i]); }
        else if (starts_with(arg, "--balance")) { balance = std::atof(argv[++i]); }
        else if (starts_with(arg, "--leveling")) { leveling = std::atof(argv[++i]); }
        else if (starts_with(arg, "--filter-q")) { filter_q = std::atof(argv[++i]); }
        else if (starts_with(arg, "--normalization")) { normalization = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--save") == 0) { save_path = argv[++i]; }
        else if (std::strcmp(arg, "--stage") == 0) { stage = argv[++i]; }
        else if (std::strcmp(arg, "--dump-qnt") == 0) { dump_qnt_path = argv[++i]; }
        else if (std::strcmp(arg, "--dump-bass") == 0) { dump_bass_path = argv[++i]; }
        else if (std::strcmp(arg, "--float") == 0) { out_float = true; }
        else if (std::strcmp(arg, "--lex-roomsize") == 0) { lexo.roomsize = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--lex-decay") == 0) { lexo.decay = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--lex-lat1") == 0) { lexo.lat1 = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--lex-lat3") == 0) { lexo.lat3 = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--lex-lat5") == 0) { lexo.lat5 = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--lex-lat6") == 0) { lexo.lat6 = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--lex-bandwidth") == 0) { lexo.bandwidth = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--lex-damping") == 0) { lexo.damping = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--lex-pre-delay") == 0) { lexo.pre_delay = std::atoi(argv[++i]); }
        else if (std::strcmp(arg, "--lex-wet") == 0) { lexo.wet = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--lex-dry") == 0) { lexo.dry = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--lex-mono") == 0) { lexo.stereo = 0; }
        else if (std::strcmp(arg, "--dly-delay") == 0) { parse_index_values(argv[++i], dlyo.delays, 8); }
        else if (std::strcmp(arg, "--dly-feedback") == 0) { parse_index_values(argv[++i], dlyo.feedback, 8); }
        else if (std::strcmp(arg, "--dly-gain") == 0) { parse_index_values(argv[++i], dlyo.gain, 8); }
        else if (std::strcmp(arg, "--dly-pan-l") == 0) { parse_index_values(argv[++i], dlyo.pan_l, 8); }
        else if (std::strcmp(arg, "--dly-pan-r") == 0) { parse_index_values(argv[++i], dlyo.pan_r, 8); }
        else if (std::strcmp(arg, "--dly-wet") == 0) { dlyo.wet = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--dly-dry") == 0) { dlyo.dry = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--dly-mono") == 0) { dlyo.stereo = 0; }
        else if (std::strcmp(arg, "--play-flags") == 0) {
            playo.aural = false;
            playo.lex = false;
            playo.wide = false;
            playo.bass = false;
            playo.headphone = false;
            const char *list = argv[++i];
            if (std::strstr(list, "aural") != nullptr) { playo.aural = true; }
            if (std::strstr(list, "lex") != nullptr) { playo.lex = true; }
            if (std::strstr(list, "wide") != nullptr) { playo.wide = true; }
            if (std::strstr(list, "bass") != nullptr) { playo.bass = true; }
            if (std::strstr(list, "headphone") != nullptr) { playo.headphone = true; }
        }
        else if (std::strcmp(arg, "--play-bypass") == 0) { playo.bypass = true; }
        else if (std::strcmp(arg, "--play-aural") == 0) {
            double values[3] = {playo.aural_drive, playo.aural_odd, playo.aural_even};
            parse_csv_doubles(argv[++i], values, 3);
            playo.aural_drive = values[0];
            playo.aural_odd = values[1];
            playo.aural_even = values[2];
        }
        else if (std::strcmp(arg, "--play-lex") == 0) {
            double values[3] = {playo.lex_roomsize, playo.lex_decay, playo.lex_lat6};
            parse_csv_doubles(argv[++i], values, 3);
            playo.lex_roomsize = values[0];
            playo.lex_decay = values[1];
            playo.lex_lat6 = values[2];
        }
        else if (std::strcmp(arg, "--play-wide") == 0) { playo.wide_intensity = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--play-bass") == 0) {
            double values[4] = {playo.bass_b0, playo.bass_b1, playo.bass_b2, playo.bass_a2};
            parse_csv_doubles(argv[++i], values, 4);
            playo.bass_b0 = values[0];
            playo.bass_b1 = values[1];
            playo.bass_b2 = values[2];
            playo.bass_a2 = values[3];
        }
        else if (std::strcmp(arg, "--play-max") == 0) { playo.max_target = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--play-wet") == 0) { playo.wet = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--play-dry") == 0) { playo.dry = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--target-level") == 0) { target_level = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--maxi-wet") == 0) { maxi_wet = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--maxi-dry") == 0) { maxi_dry = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--aural-drive") == 0) { aural_drive = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--spectrum-out") == 0) { spectrum_out = argv[++i]; }
        else if (std::strcmp(arg, "--spectrum-sensitivity") == 0) { spectrum_sensitivity = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--spectrum-time-constant") == 0) { spectrum_time_constant = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--spectrum-delay") == 0) { spectrum_delay = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--aural-odd") == 0) { aural_odd = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--aural-even") == 0) { aural_even = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--aural-wet") == 0) { aural_wet = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--aural-dry") == 0) { aural_dry = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--wide-intensity") == 0) { wide_intensity = std::atof(argv[++i]); }
        else if (std::strcmp(arg, "--wide-bypass") == 0) { wide_bypass = 1; }
        else if (starts_with(arg, "--effect")) {
            std::string spec = argv[++i];
            size_t eq = spec.find('=');
            if (eq == std::string::npos) { usage(); return 2; }
            DfxDsp::Effect effect;
            if (!parse_effect_name(spec.substr(0, eq), &effect)) {
                std::fprintf(stderr, "未知效果: %s\n", spec.substr(0, eq).c_str());
                return 2;
            }
            effects.emplace_back(effect, std::atof(spec.c_str() + eq + 1));
        } else if (starts_with(arg, "--eq-band")) {
            std::string spec = argv[++i];
            size_t eq = spec.find('=');
            size_t colon = spec.find(':');
            if (eq == std::string::npos || colon == std::string::npos || colon < eq) { usage(); return 2; }
            int index = std::atoi(spec.substr(0, eq).c_str());
            double freq = std::atof(spec.substr(eq + 1, colon - eq - 1).c_str());
            double boost = std::atof(spec.substr(colon + 1).c_str());
            eq_bands.emplace_back(index, std::make_pair(freq, boost));
        } else {
            usage();
            return 2;
        }
    }
    const bool spectrum_stage_main = (stage != nullptr) && std::strcmp(stage, "spectrum") == 0;
    if (dump_qnt_path != nullptr) {
        return run_dump_qnt(dump_qnt_path);
    }
    if (dump_bass_path != nullptr) {
        return run_dump_bass(dump_bass_path, rate);
    }

    if (save_path == nullptr && in_path == nullptr) {
        usage();
        return 2;
    }
    if (save_path == nullptr && out_path == nullptr && !spectrum_stage_main) {
        usage();
        return 2;
    }
    if (save_path != nullptr && in_path != nullptr) {
        usage();
        return 2;
    }

    if (stage != nullptr) {
        return run_stage(stage, in_path, out_path, aural_drive, aural_odd, aural_even, aural_wet,
                         aural_dry, wide_intensity, wide_bypass, bands, eq_bands, filter_q,
                         master_gain, balance, normalization, leveling, target_level, maxi_wet,
                         maxi_dry,
                         spectrum_out.empty() ? nullptr : spectrum_out.c_str(),
                         spectrum_sensitivity, spectrum_time_constant, spectrum_delay,
                         lexo, dlyo, playo, out_float);
    }

    if (save_path != nullptr) {
        DfxDsp dsp;
        if (dsp.setSignalFormat(16, 2, 48000, 16) != 0) {
            std::fprintf(stderr, "dfx-ref: setSignalFormat 失败\n");
            return 1;
        }
        dsp.eqOn(eq_on != 0);
        if (bands > 0) { dsp.setNumBands(bands); }
        dsp.setMasterGain(static_cast<float>(master_gain));
        dsp.setBalance(static_cast<float>(balance));
        dsp.setVolumeLeveling(static_cast<float>(leveling));
        dsp.setFilterQ(static_cast<float>(filter_q));
        for (const auto &entry : effects) {
            dsp.setEffectValue(entry.first, static_cast<float>(entry.second));
        }
        for (const auto &entry : eq_bands) {
            dsp.setEqBandFrequency(entry.first, static_cast<float>(entry.second.first));
            dsp.setEqBandBoostCut(entry.first, static_cast<float>(entry.second.second));
        }
        if (dsp.savePreset(widen(preset_name), widen(save_path)) != 0) {
            std::fprintf(stderr, "dfx-ref: 保存预设失败: %s\n", save_path);
            return 1;
        }
#ifndef _WIN32
        /* valsSave() 用 Windows 的反斜杠拼路径，Linux 上会得到一个带反斜杠的文件名。 */
        {
            std::string joined(save_path);
            joined += "\\";
            joined += preset_name;
            joined += ".fac";
            std::string wanted(save_path);
            wanted += "/";
            wanted += preset_name;
            wanted += ".fac";
            if (std::rename(joined.c_str(), wanted.c_str()) != 0) {
                std::fprintf(stderr, "dfx-ref: 重命名预设失败: %s\n", joined.c_str());
                return 1;
            }
            /* valsSave() 在注释为空时不写那一行，而读取端假定它总存在；这里补上。 */
            {
                std::FILE *source = std::fopen(wanted.c_str(), "r");
                if (source == nullptr) {
                    std::fprintf(stderr, "dfx-ref: 无法读回预设: %s\n", wanted.c_str());
                    return 1;
                }
                std::vector<std::string> lines;
                char buffer[1024];
                while (std::fgets(buffer, (int)sizeof(buffer), source) != nullptr) {
                    lines.push_back(buffer);
                }
                std::fclose(source);
                if (lines.size() >= 3 && lines[2].compare(0, 2, "0:") == 0) {
                    lines.insert(lines.begin() + 2, std::string(preset_name) + "\n");
                }
                std::FILE *target = std::fopen(wanted.c_str(), "w");
                if (target == nullptr) {
                    std::fprintf(stderr, "dfx-ref: 无法重写预设: %s\n", wanted.c_str());
                    return 1;
                }
                for (const auto &line : lines) {
                    std::fputs(line.c_str(), target);
                }
                std::fclose(target);
            }
        }
#endif
        std::printf("dfx-ref: saved preset %s\n", save_path);
        return 0;
    }

    Wav input;
    std::string error;
    if (!load_wav(in_path, &input, &error)) {
        std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
        return 1;
    }
    if (rate == 0) { rate = static_cast<int>(input.sample_rate); }
    if (channels == 0) { channels = input.channels; }
    if (rate <= 0 || channels <= 0) {
        std::fprintf(stderr, "dfx-ref: 采样率/声道数无效\n");
        return 1;
    }

    DfxDsp dsp;
    if (dsp.setSignalFormat(16, channels, rate, 16) != 0) {
        std::fprintf(stderr, "dfx-ref: setSignalFormat 失败\n");
        return 1;
    }
    if (preset_path != nullptr) {
        if (dsp.loadPreset(widen(preset_path)) != 0) {
            std::fprintf(stderr, "dfx-ref: 加载预设失败: %s\n", preset_path);
            return 1;
        }
    }
    dsp.powerOn(power != 0);
    dsp.eqOn(eq_on != 0);
    if (bands > 0) { dsp.setNumBands(bands); }
    dsp.setMasterGain(static_cast<float>(master_gain));
    dsp.setBalance(static_cast<float>(balance));
    dsp.setVolumeLeveling(static_cast<float>(leveling));
    dsp.setFilterQ(static_cast<float>(filter_q));
    for (const auto &entry : effects) {
        dsp.setEffectValue(entry.first, static_cast<float>(entry.second));
    }
    for (const auto &entry : eq_bands) {
        dsp.setEqBandFrequency(entry.first, static_cast<float>(entry.second.first));
        dsp.setEqBandBoostCut(entry.first, static_cast<float>(entry.second.second));
    }

    if (std::getenv("VOXFICERE_DFX_DEBUG") != nullptr) {
        std::fprintf(stderr, "[dbg] bands=%d eqOn=%d gain=%.2f bass=%.3f eqBand3=%.3f\n",
                     dsp.getNumEqBands(), 0, (double)dsp.getMasterGain(),
                     (double)dsp.getEffectValue(DfxDsp::Effect::Bass), (double)dsp.getEqBandBoostCut(3));
    }

    /* 让 dfxp 把新参数下发到 DSP（setter 只改注册表/会话，需要一次格式重协商才会生效）。 */
    if (std::getenv("VOXFICERE_DFX_REAPPLY") != nullptr) {
        dsp.setSignalFormat(16, channels, rate, 16);
    }

    size_t frames = input.samples.size() / static_cast<size_t>(channels);
    std::vector<short> src(frames * static_cast<size_t>(channels));
    // 输入若为多声道，只取前 channels 个声道；单声道时复制到每个声道。
    for (size_t frame = 0; frame < frames; ++frame) {
        for (int channel = 0; channel < channels; ++channel) {
            size_t index = frame * static_cast<size_t>(input.channels) + static_cast<size_t>(channel % input.channels);
            src[frame * static_cast<size_t>(channels) + static_cast<size_t>(channel)] = input.samples[index];
        }
    }
    std::vector<short> dst(src.size(), 0);
    const int chunk_frames = 256;
    for (size_t offset = 0; offset < frames; offset += chunk_frames) {
        int count = static_cast<int>(std::min(static_cast<size_t>(chunk_frames), frames - offset));
        short *in_ptr = src.data() + offset * static_cast<size_t>(channels);
        short *out_ptr = dst.data() + offset * static_cast<size_t>(channels);
        if (dsp.processAudio(in_ptr, out_ptr, count, 0) != 0) {
            std::fprintf(stderr, "dfx-ref: processAudio 失败（偏移 %zu）\n", offset);
            return 1;
        }
    }

    Wav output;
    output.sample_rate = static_cast<uint32_t>(rate);
    output.channels = static_cast<uint16_t>(channels);
    output.bits_per_sample = 16;
    output.samples = dst;
    if (!save_wav(out_path, output, &error)) {
        std::fprintf(stderr, "dfx-ref: %s\n", error.c_str());
        return 1;
    }

    double peak = 0.0;
    double sum_squares = 0.0;
    uint64_t checksum = 0;
    for (short sample : dst) {
        double value = static_cast<double>(sample) / 32768.0;
        double magnitude = std::fabs(value);
        if (magnitude > peak) { peak = magnitude; }
        sum_squares += value * value;
        checksum = checksum * 1315423911u + static_cast<uint16_t>(sample);
    }
    double rms = dst.empty() ? 0.0 : std::sqrt(sum_squares / static_cast<double>(dst.size()));
    std::printf("dfx-ref: frames=%zu channels=%d rate=%d peak=%.6f rms=%.6f checksum=%016llx\n",
                frames, channels, rate, peak, rms, static_cast<unsigned long long>(checksum));
    return 0;
}
