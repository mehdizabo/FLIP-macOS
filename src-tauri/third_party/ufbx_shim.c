// Minimal C shim over ufbx: returns unindexed triangle soup (3 doubles per corner).
#include "ufbx.h"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// Must match MAX_TRIANGLES in src/engines/mesh3d/mod.rs. The cap is enforced here,
// before allocating the output buffer, so a hostile FBX cannot make us allocate
// gigabytes; the Rust caller re-checks the returned count as well.
#define UFBX_SHIM_MAX_TRIANGLES ((size_t)2000000)
#define UFBX_SHIM_MAX_CORNERS (UFBX_SHIM_MAX_TRIANGLES * 3)

static int ufbx_shim_fail(ufbx_scene *scene, char *errbuf, size_t errbuf_len,
                          const char *msg, int code) {
    if (scene) ufbx_free_scene(scene);
    if (errbuf && errbuf_len) snprintf(errbuf, errbuf_len, "%s", msg);
    return code;
}

int ufbx_extract(const char *path, double **out_positions, size_t *out_corners,
                 size_t *out_meshes, char *errbuf, size_t errbuf_len) {
    if (errbuf && errbuf_len) errbuf[0] = '\0';
    if (!out_positions || !out_corners || !out_meshes) return 4;
    *out_positions = NULL;
    *out_corners = 0;
    *out_meshes = 0;
    if (!path) {
        if (errbuf && errbuf_len) snprintf(errbuf, errbuf_len, "null path");
        return 1;
    }

    ufbx_load_opts opts;
    memset(&opts, 0, sizeof(opts));
    ufbx_error error;
    memset(&error, 0, sizeof(error));
    ufbx_scene *scene = ufbx_load_file(path, &opts, &error);
    if (!scene) {
        if (errbuf && errbuf_len) {
            char desc[512];
            desc[0] = '\0';
            ufbx_format_error(desc, sizeof(desc), &error);
            snprintf(errbuf, errbuf_len, "%s", desc[0] ? desc : "failed to load FBX");
        }
        return 1;
    }

    // Pass 1: count corners (3 per triangle, times instances) without allocating.
    size_t total_corners = 0;
    size_t mesh_count = 0;
    for (size_t mi = 0; mi < scene->meshes.count; mi++) {
        ufbx_mesh *m = scene->meshes.data[mi];
        if (!m || m->num_triangles == 0) continue;
        size_t instances = m->instances.count > 0 ? m->instances.count : 1;
        // Overflow-safe cap checks: num_triangles * 3 * instances <= MAX_CORNERS.
        if (m->num_triangles > UFBX_SHIM_MAX_CORNERS / 3
                || instances > UFBX_SHIM_MAX_CORNERS / (m->num_triangles * 3)) {
            return ufbx_shim_fail(scene, errbuf, errbuf_len,
                "mesh has too many triangles for the MAX_TRIANGLES limit", 3);
        }
        size_t mesh_corners = m->num_triangles * 3 * instances;
        if (mesh_corners > UFBX_SHIM_MAX_CORNERS - total_corners) {
            return ufbx_shim_fail(scene, errbuf, errbuf_len,
                "scene has more triangles than the MAX_TRIANGLES limit allows", 3);
        }
        total_corners += mesh_corners;
        mesh_count++;
    }

    // Pass 2: fill unindexed corners (3 doubles per corner: x,y,z).
    double *pos = NULL;
    if (total_corners > 0) {
        pos = (double *)malloc(total_corners * 3 * sizeof(double));
        if (!pos) {
            return ufbx_shim_fail(scene, errbuf, errbuf_len, "out of memory", 2);
        }
    }

    size_t w = 0;
    uint32_t *tri = NULL;
    size_t tri_cap = 0;
    for (size_t mi = 0; mi < scene->meshes.count; mi++) {
        ufbx_mesh *m = scene->meshes.data[mi];
        if (!m || m->num_triangles == 0) continue;
        size_t need = m->max_face_triangles * 3 + 3;
        if (need > tri_cap) {
            uint32_t *grown = (uint32_t *)realloc(tri, need * sizeof(uint32_t));
            if (!grown) continue;
            tri = grown;
            tri_cap = need;
        }
        size_t instances = m->instances.count > 0 ? m->instances.count : 1;
        for (size_t ii = 0; ii < instances; ii++) {
            ufbx_matrix xf = ufbx_identity_matrix;
            if (m->instances.count > 0) {
                xf = m->instances.data[ii]->geometry_to_world;
            }
            for (size_t fi = 0; fi < m->num_faces; fi++) {
                ufbx_face face = m->faces.data[fi];
                if (face.num_indices < 3) continue;
                // Returns the number of TRIANGLES written (3x that many indices).
                uint32_t ntri = ufbx_triangulate_face(tri, tri_cap, m, face);
                for (uint32_t k = 0; k < ntri * 3; k += 3) {
                    for (int c = 0; c < 3; c++) {
                        ufbx_vec3 v = ufbx_get_vertex_vec3(&m->vertex_position, tri[k + c]);
                        ufbx_vec3 t = ufbx_transform_position(&xf, v);
                        pos[w * 3 + 0] = (double)t.x;
                        pos[w * 3 + 1] = (double)t.y;
                        pos[w * 3 + 2] = (double)t.z;
                        w++;
                    }
                }
            }
        }
    }
    free(tri);
    ufbx_free_scene(scene);

    if (w == 0) {
        free(pos);
        pos = NULL;
    }

    *out_positions = pos;
    *out_corners = w;
    *out_meshes = mesh_count;
    return 0;
}

void ufbx_release(double *positions) { free(positions); }
