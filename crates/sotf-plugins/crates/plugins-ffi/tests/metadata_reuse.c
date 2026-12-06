#include "sotf_audio_plugin_ffi.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

/* Compile separately against the shipped header and link to plugins-ffi. */
int main(int argc, char **argv) {
    struct PluginHandle *handle = plugin_create(
        "Crossover", "{\"type\":\"LR24\",\"frequency\":930,\"output\":\"both\"}",
        48000, 2, 4);
    assert(handle);
    struct PluginHandle *other = plugin_create(
        "Crossover", "{\"type\":\"LR48\",\"frequency\":930,\"output\":\"both\"}",
        48000, 2, 4);
    assert(other);
    size_t lengths[2] = {0, 0};
    uint8_t *presets[2] = {
        plugin_export_preset_json(other, "LR48", &lengths[0]),
        plugin_export_preset_json(handle, "LR24", &lengths[1]),
    };
    assert(presets[0] && presets[1]);
    plugin_destroy(other);
    const struct ParameterInfo *seen[1001];
    double defaults[1001];
    const struct ParameterInfo *old[16];
    struct ParameterInfo old_values[16];
    char old_ids[16][128], old_names[16][128], old_units[16][64];
    int old_count = plugin_get_parameter_count(handle);
    assert(old_count > 0 && old_count <= 16);
    for (int i = 0; i < old_count; ++i) {
        old[i] = plugin_get_parameter_info(handle, (size_t)i);
        assert(old[i] && old[i]->id && old[i]->name && old[i]->unit);
        old_values[i] = *old[i];
        assert(strlen(old[i]->id) < sizeof old_ids[i]);
        assert(strlen(old[i]->name) < sizeof old_names[i]);
        assert(strlen(old[i]->unit) < sizeof old_units[i]);
        strcpy(old_ids[i], old[i]->id);
        strcpy(old_names[i], old[i]->name);
        strcpy(old_units[i], old[i]->unit);
    }
    size_t unique = 0;
    for (size_t i = 0; i <= 1000; ++i) {
        if (i) {
            size_t preset = (i - 1) % 2;
            int result = plugin_import_preset_json(handle, presets[preset], lengths[preset]);
            if (result != 0) {
                fprintf(stderr, "restore failed at %zu: %s\n", i, plugin_get_last_error());
                return 1;
            }
        }
        const struct ParameterInfo *info = plugin_get_parameter_info(handle, 0);
        assert(info && strcmp(info->id, "type") == 0);
        assert(info->default_value == (i % 2 ? 3.0 : 0.0));
        assert(plugin_get_parameter(handle, "type") == (i % 2 ? 0.25 : 0.0));
        size_t j = 0;
        while (j < unique && seen[j] != info) ++j;
        if (j == unique) {
            seen[unique] = info;
            defaults[unique++] = info->default_value;
        }
        for (j = 0; j < unique; ++j) {
            assert(strcmp(seen[j]->id, "type") == 0);
            assert(seen[j]->default_value == defaults[j]);
        }
        for (int k = 0; k < old_count; ++k) {
            assert(strcmp(old[k]->id, old_ids[k]) == 0);
            assert(strcmp(old[k]->name, old_names[k]) == 0);
            assert(strcmp(old[k]->unit, old_units[k]) == 0);
            assert(old[k]->min_value == old_values[k].min_value);
            assert(old[k]->max_value == old_values[k].max_value);
            assert(old[k]->default_value == old_values[k].default_value);
            assert(old[k]->steps == old_values[k].steps);
            assert(old[k]->logarithmic == old_values[k].logarithmic);
        }
    }
    printf("1000 restores: %zu distinct descriptor-set addresses\n", unique);
    if (argc > 1 && strcmp(argv[1], "--require-reuse") == 0) assert(unique == 2);
    plugin_free_state(presets[0], lengths[0]);
    plugin_free_state(presets[1], lengths[1]);
    plugin_destroy(handle);
    return 0;
}
