// Standalone CLAP host; compile against caller-supplied official CLAP headers.
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <clap/clap.h>
#include <dlfcn.h>
#include <math.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

typedef struct {
  unsigned char bytes[1048576];
  size_t len, pos;
} memory_t;
static int64_t write_state(const clap_ostream_t *s, const void *buf,
                           uint64_t n) {
  memory_t *m = s->ctx;
  if (n > sizeof(m->bytes) - m->len)
    return -1;
  memcpy(m->bytes + m->len, buf, (size_t)n);
  m->len += (size_t)n;
  return (int64_t)n;
}
static int64_t read_state(const clap_istream_t *s, void *buf, uint64_t n) {
  memory_t *m = s->ctx;
  if (n > m->len - m->pos)
    n = m->len - m->pos;
  memcpy(buf, m->bytes + m->pos, (size_t)n);
  m->pos += (size_t)n;
  return (int64_t)n;
}
static uint32_t no_events(const clap_input_events_t *e) {
  (void)e;
  return 0;
}
static const clap_event_header_t *no_event(const clap_input_events_t *e,
                                           uint32_t i) {
  (void)e;
  (void)i;
  return NULL;
}
static bool accept_event(const clap_output_events_t *e,
                         const clap_event_header_t *v) {
  (void)e;
  (void)v;
  return true;
}
static uint32_t one_event(const clap_input_events_t *e) {
  (void)e;
  return 1;
}
static const clap_event_header_t *first_event(const clap_input_events_t *e,
                                              uint32_t i) {
  return i == 0 ? &((const clap_event_param_value_t *)e->ctx)->header : NULL;
}

static const void *extension(const clap_host_t *host, const char *id) {
  (void)host;
  (void)id;
  return NULL;
}
static void request(const clap_host_t *host) { (void)host; }
static const clap_host_t host = {
    .clap_version = CLAP_VERSION_INIT,
    .name = "SOTF QA",
    .vendor = "SOTF",
    .url = "",
    .version = "1",
    .get_extension = extension,
    .request_restart = request,
    .request_process = request,
    .request_callback = request,
};
int main(int argc, char **argv) {
  assert(argc == 5);
  assert(strcmp(argv[3], "catalog") == 0 || strcmp(argv[3], "offline") == 0 ||
         strcmp(argv[3], "switch") == 0 ||
         strcmp(argv[3], "unaffected-switch") == 0);
  void *lib = dlopen(argv[2], RTLD_LOCAL | RTLD_NOW);
  if (!lib) {
    fprintf(stderr, "%s\n", dlerror());
    return 1;
  }
  const clap_plugin_entry_t *entry = dlsym(lib, "clap_entry");
  assert(entry && entry->init(argv[1]));
  const clap_plugin_factory_t *factory =
      entry->get_factory(CLAP_PLUGIN_FACTORY_ID);
  assert(factory && factory->get_plugin_count(factory) == 1);
  const char *id = factory->get_plugin_descriptor(factory, 0)->id;
  assert(strcmp(id, argv[4]) == 0);
  const bool is_dither = strcmp(id, "org.spinorama.sotf.dither") == 0;
  const clap_plugin_t *p = factory->create_plugin(factory, &host, id);
  assert(p && p->init(p));
  const clap_plugin_params_t *params = p->get_extension(p, CLAP_EXT_PARAMS);
  assert(params);
  uint32_t count = params->count(p), writable = 0;
  clap_param_info_t first_writable = {0};
  double selected = 0.0, automated = 0.0;
  printf("%s: %u parameters\n", id, count);
  for (uint32_t i = 0; i < count; i++) {
    clap_param_info_t info;
    assert(params->get_info(p, i, &info));
    if (info.flags & CLAP_PARAM_IS_STEPPED) {
      double current, parsed;
      char canonical[CLAP_NAME_SIZE], fractional[CLAP_NAME_SIZE];
      assert(info.default_value == trunc(info.default_value));
      assert(params->get_value(p, info.id, &current) &&
             current == trunc(current));
      assert(params->value_to_text(p, info.id, current, canonical,
                                   sizeof(canonical)));
      assert(params->text_to_value(p, info.id, canonical, &parsed) &&
             parsed == current);
      if (info.min_value < info.max_value) {
        assert(params->value_to_text(p, info.id, info.min_value, canonical,
                                     sizeof(canonical)));
        assert(params->value_to_text(p, info.id, info.min_value + 0.75,
                                     fractional, sizeof(fractional)));
        assert(strcmp(canonical, fractional) == 0);
      }
    }
    if (is_dither)
      assert(strcmp(info.name, "Seed") != 0);
    if (!(info.flags & CLAP_PARAM_IS_READONLY)) {
      if (!writable || strcmp(info.name, first_writable.name) < 0 ||
          (strcmp(info.name, first_writable.name) == 0 &&
           info.id < first_writable.id))
        first_writable = info;
      ++writable;
    }
    printf("  %s flags=%u readonly=%d hidden=%d bounds=[%.3g, %.3g]\n",
           info.name, info.flags, !!(info.flags & CLAP_PARAM_IS_READONLY),
           !!(info.flags & CLAP_PARAM_IS_HIDDEN), info.min_value,
           info.max_value);
  }
  printf("writable=%u\n", writable);
  bool exercise_automation = writable && strcmp(argv[3], "catalog") == 0;
  if (exercise_automation) {
    double before, after;
    assert(params->get_value(p, first_writable.id, &before));
    selected = before == first_writable.min_value ? first_writable.max_value
                                                  : first_writable.min_value;
    automated = before;
    clap_event_param_value_t change = {
        .header = {sizeof(clap_event_param_value_t), 0,
                   CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_PARAM_VALUE, 0},
        .param_id = first_writable.id,
        .note_id = -1,
        .port_index = -1,
        .channel = -1,
        .key = -1,
        .value = selected,
    };
    const clap_input_events_t events = {
        .ctx = &change, .size = one_event, .get = first_event};
    const clap_output_events_t replies = {.try_push = accept_event};
    if (is_dither) {
      assert(strcmp(first_writable.name, "Bit Depth") == 0);
      change.value = 1.75;
      params->flush(p, &events, &replies);
      assert(params->get_value(p, first_writable.id, &after) && after == 1.0);
      change.value = selected;
    }
    params->flush(p, &events, &replies);
    assert(params->get_value(p, first_writable.id, &after) &&
           after == selected && after != before);
    printf("flushed %s from %.6g to %.6g\n", first_writable.name, before,
           after);
  }
  const clap_plugin_t *q = factory->create_plugin(factory, &host, id);
  assert(q && q->init(q));
  const clap_plugin_state_t *sp = p->get_extension(p, CLAP_EXT_STATE);
  const clap_plugin_state_t *sq = q->get_extension(q, CLAP_EXT_STATE);
  assert(sp && sq);
  static memory_t saved, restored;
  const clap_ostream_t out_state = {.ctx = &saved, .write = write_state};
  const clap_istream_t in_state = {.ctx = &saved, .read = read_state};
  const clap_ostream_t out_restored = {.ctx = &restored, .write = write_state};
  if (is_dither) {
    // The original native preset codec stores the seed as a signed integer.
    // This value cannot be round-tripped through a single-precision float.
    const char legacy[] =
        "{\"version\":\"0.6.1\",\"params\":{\"seed\":{\"i32\":16777217}},\"fields\":{}}";
    static memory_t preset;
    const uint64_t length = sizeof(legacy) - 1;
    for (unsigned byte = 0; byte < 8; ++byte)
      preset.bytes[byte] = (unsigned char)(length >> (8 * byte));
    memcpy(preset.bytes + 8, legacy, length);
    preset.len = 8 + length;
    const clap_istream_t stream = {.ctx = &preset, .read = read_state};
    assert(sp->load(p, &stream));
  }
  assert(sp->save(p, &out_state) && saved.len > 0);
  if (is_dither) {
    assert(saved.len > 8 && saved.len < sizeof(saved.bytes));
    saved.bytes[saved.len] = 0;
    assert(strstr((const char *)saved.bytes + 8, "\"seed\":{\"i32\":16777217}"));
  }
  assert(sq->load(q, &in_state) && sq->save(q, &out_restored));
  assert(saved.len == restored.len &&
         memcmp(saved.bytes, restored.bytes, saved.len) == 0);
  const clap_plugin_audio_ports_t *ports =
      p->get_extension(p, CLAP_EXT_AUDIO_PORTS);
  assert(ports);
  uint32_t ni = ports->count(p, true), no = ports->count(p, false);
  assert(ni <= 16 && no > 0 && no <= 16);
  clap_audio_buffer_t in[16] = {0}, out1[16] = {0}, out2[16] = {0};
  float samples_in[16][8][128] = {{{0}}}, samples1[16][8][128] = {{{0}}},
        samples2[16][8][128] = {{{0}}};
  float *in_ptr[16][8], *out1_ptr[16][8], *out2_ptr[16][8];
  for (uint32_t i = 0; i < ni + no; i++) {
    bool input = i < ni;
    uint32_t j = input ? i : i - ni;
    clap_audio_port_info_t info;
    assert(ports->get(p, j, input, &info) && info.channel_count <= 8);
    printf("%s port %u: %u channels\n", input ? "input" : "output", j,
           info.channel_count);
    for (uint32_t c = 0; c < info.channel_count; c++) {
      if (input)
        in_ptr[j][c] = samples_in[j][c];
      else {
        out1_ptr[j][c] = samples1[j][c];
        out2_ptr[j][c] = samples2[j][c];
      }
    }
    if (input) {
      in[j].data32 = in_ptr[j];
      in[j].channel_count = info.channel_count;
    } else {
      out1[j].data32 = out1_ptr[j];
      out2[j].data32 = out2_ptr[j];
      out1[j].channel_count = out2[j].channel_count = info.channel_count;
    }
  }
  if (strcmp(argv[3], "offline") == 0) {
    const clap_plugin_render_t *rp = p->get_extension(p, CLAP_EXT_RENDER);
    const clap_plugin_render_t *rq = q->get_extension(q, CLAP_EXT_RENDER);
    assert(rp && rq && !rp->has_hard_realtime_requirement(p) &&
           !rq->has_hard_realtime_requirement(q));
    assert(rp->set(p, CLAP_RENDER_OFFLINE) && rq->set(q, CLAP_RENDER_OFFLINE));
    printf("offline mode accepted\n");
  }
  assert(p->activate(p, 48000, 1, 128) && q->activate(q, 48000, 1, 128));
  if (strcmp(argv[3], "switch") == 0) {
    const clap_plugin_render_t *rp = p->get_extension(p, CLAP_EXT_RENDER);
    const clap_plugin_render_t *rq = q->get_extension(q, CLAP_EXT_RENDER);
    assert(rp && rq && rp->set(p, CLAP_RENDER_REALTIME) &&
           rq->set(q, CLAP_RENDER_REALTIME));
    assert(!rp->set(p, CLAP_RENDER_OFFLINE) &&
           !rq->set(q, CLAP_RENDER_OFFLINE));
    p->deactivate(p);
    q->deactivate(q);
    assert(rp->set(p, CLAP_RENDER_OFFLINE) && rq->set(q, CLAP_RENDER_OFFLINE));
    assert(p->activate(p, 48000, 1, 128) && q->activate(q, 48000, 1, 128));
    assert(rp->set(p, CLAP_RENDER_OFFLINE) && rq->set(q, CLAP_RENDER_OFFLINE));
    assert(!rp->set(p, CLAP_RENDER_REALTIME) &&
           !rq->set(q, CLAP_RENDER_REALTIME));
    printf("active change refused; no-ops and inactive change accepted\n");
  }
  if (strcmp(argv[3], "unaffected-switch") == 0) {
    const clap_plugin_render_t *rp = p->get_extension(p, CLAP_EXT_RENDER);
    const clap_plugin_render_t *rq = q->get_extension(q, CLAP_EXT_RENDER);
    assert(rp && rq && rp->set(p, CLAP_RENDER_OFFLINE) &&
           rq->set(q, CLAP_RENDER_OFFLINE));
    printf("unaffected active change accepted\n");
  }
  const clap_plugin_latency_t *lp = p->get_extension(p, CLAP_EXT_LATENCY);
  const clap_plugin_latency_t *lq = q->get_extension(q, CLAP_EXT_LATENCY);
  uint32_t latency = lp ? lp->get(p) : 0;
  assert(latency == (lq ? lq->get(q) : 0));
  uint32_t blocks = (latency + 8192 + 127) / 128;
  assert(blocks <= 2048);
  printf("ports in=%u out=%u latency=%u frames=%u\n", ni, no, latency,
         blocks * 128);
  assert(p->start_processing(p) && q->start_processing(q));
  const clap_input_events_t ev_in = {.size = no_events, .get = no_event};
  const clap_output_events_t ev_out = {.try_push = accept_event};
  const clap_event_param_value_t automation = {
      .header = {sizeof(clap_event_param_value_t), 64, CLAP_CORE_EVENT_SPACE_ID,
                 CLAP_EVENT_PARAM_VALUE, 0},
      .param_id = first_writable.id,
      .note_id = -1,
      .port_index = -1,
      .channel = -1,
      .key = -1,
      .value = automated,
  };
  const clap_input_events_t automation_events = {
      .ctx = (void *)&automation, .size = one_event, .get = first_event};
  clap_process_t block = {.frames_count = 128,
                          .audio_inputs = in,
                          .audio_outputs = out1,
                          .audio_inputs_count = ni,
                          .audio_outputs_count = no,
                          .in_events = &ev_in,
                          .out_events = &ev_out};
  double energy = 0, reference_error = 0;
  for (uint32_t n = 0; n < blocks; n++) {
    for (uint32_t i = 0; i < ni; i++)
      for (uint32_t c = 0; c < in[i].channel_count; c++)
        for (int f = 0; f < 128; f++)
          samples_in[i][c][f] =
              0.1f * sinf((float)(n * 128 + f) * 0.037f + (float)c + (float)i) +
              (n == 1 && f == 31 ? 0.2f + 0.01f * (float)(i + c) : 0.0f);
    block.steady_time = (int64_t)n * 128;
    block.in_events = n == 1 && exercise_automation &&
                              (first_writable.flags & CLAP_PARAM_IS_AUTOMATABLE)
                          ? &automation_events
                          : &ev_in;
    block.audio_outputs = out1;
    clap_process_status status1 = p->process(p, &block);
    assert(status1 != CLAP_PROCESS_ERROR);
    block.audio_outputs = out2;
    clap_process_status status2 = q->process(q, &block);
    assert(status2 != CLAP_PROCESS_ERROR);
    if (n == blocks - 1)
      printf("final process statuses=%d,%d input=%g output=%g\n", status1,
             status2, ni ? samples_in[0][0][0] : 0, samples1[0][0][0]);
    if (block.in_events == &automation_events) {
      double v1, v2;
      const clap_plugin_params_t *qp = q->get_extension(q, CLAP_EXT_PARAMS);
      assert(params->get_value(p, first_writable.id, &v1) &&
             qp->get_value(q, first_writable.id, &v2));
      assert(fabs(v1 - automated) < 1e-4 && fabs(v2 - automated) < 1e-4);
      printf("automated %s to %.6g at frame 64\n", first_writable.name,
             automated);
    }
    for (uint32_t i = 0; i < no; i++)
      for (uint32_t c = 0; c < out1[i].channel_count; c++)
        for (int f = 0; f < 128; f++) {
          float a = samples1[i][c][f], b = samples2[i][c][f];
          if (!isfinite(a) || !isfinite(b) || fabsf(a - b) >= 1e-6f) {
            fprintf(stderr,
                    "audio mismatch port=%u channel=%u frame=%u before=%g "
                    "restored=%g\n",
                    i, c, n * 128 + (uint32_t)f, a, b);
            return 1;
          }
          energy += a * a;
          if (strcmp(argv[4], "org.spinorama.sotf.linear-phase-eq") == 0 &&
              (strcmp(argv[3], "offline") == 0 ||
               strcmp(argv[3], "switch") == 0) &&
              n * 128 + (uint32_t)f >= latency) {
            uint32_t source = n * 128 + (uint32_t)f - latency;
            float expected = 0.1f * sinf((float)source * 0.037f + (float)c) +
                             (source == 159 ? 0.2f + 0.01f * (float)c : 0.0f);
            reference_error = fmax(reference_error, fabs((double)a - expected));
          }
        }
    if (strcmp(argv[3], "catalog") == 0) {
      // Real-time mode needs time for worker-backed plugins between callbacks.
      const struct timespec delay = {.tv_sec = 0, .tv_nsec = 4000000};
      nanosleep(&delay, NULL);
    }
  }
  printf(
      "state bytes=%zu; restored audio matched over %u frames; energy=%.6g%s\n",
      saved.len, blocks * 128, energy, energy == 0 ? " (silent)" : "");
  if (strcmp(argv[4], "org.spinorama.sotf.linear-phase-eq") == 0 &&
      (strcmp(argv[3], "offline") == 0 || strcmp(argv[3], "switch") == 0)) {
    printf("flat-response latency-aligned maximum error=%.9g\n",
           reference_error);
    assert(reference_error < 1e-5);
  }
  if (energy == 0)
    return 1;
  p->stop_processing(p);
  q->stop_processing(q);
  p->deactivate(p);
  q->deactivate(q);
  q->destroy(q);
  p->destroy(p);
  entry->deinit();
  dlclose(lib);
  return 0;
}
