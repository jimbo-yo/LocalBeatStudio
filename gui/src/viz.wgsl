// LocalBeat Studio's GPU visualizer styles (viz_gpu.rs). Every style draws
// into an off-screen image; fs_composite copies it into egui's window.

struct U {
    view_proj: mat4x4<f32>,
    sky: vec4<f32>,
    horizon: vec4<f32>,
    ground: vec4<f32>,
    low: vec4<f32>,
    mid: vec4<f32>,
    high: vec4<f32>,
    spark: vec4<f32>,
    a: vec4<f32>, // time, beat, energy, live
    b: vec4<f32>, // aspect, travel, spin, row_frac
    c: vec4<f32>, // rows of history, bands, horizon y (NDC), particle tail
    d: vec4<f32>, // image width, height (px), sRGB target, bass
    e: vec4<f32>, // style (0 terrain, 1 particles, 2 liquid), mids, eye x, eye y
    f: vec4<f32>, // eye z, terrain height scale, frame time (s), -
};

@group(0) @binding(0) var<uniform> u: U;
// Spectrum history: x = band, y = row (0 = newest).
@group(0) @binding(1) var hist: texture_2d<f32>;
// The newest audio, 1024 samples in a row.
@group(0) @binding(2) var wave: texture_2d<f32>;
@group(1) @binding(0) var img: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;

const TERRAIN_COLS: u32 = 193u;
const TERRAIN_ROWS: u32 = 160u;
const TERRAIN_DEPTH: f32 = 7.0;
const TERRAIN_HALF_WIDTH: f32 = 1.9;
const FAR: f32 = 4.0;
const PI: f32 = 3.14159265;

fn hash(n: u32) -> u32 {
    var x = n;
    x = x ^ (x >> 16u);
    x = x * 0x7feb352du;
    x = x ^ (x >> 15u);
    x = x * 0x846ca68bu;
    x = x ^ (x >> 16u);
    return x;
}

fn rnd(n: u32) -> f32 {
    return f32(hash(n) >> 8u) / 16777216.0;
}

// ---------------------------------------------------------------- full-screen

struct FsIn {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// One triangle over the whole target; uv (0,0) = top left.
@vertex
fn vs_full(@builtin(vertex_index) i: u32) -> FsIn {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var o: FsIn;
    o.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    o.uv = vec2<f32>(x, y);
    return o;
}

// The background: for the terrain a sky with a sun on the horizon, for the
// particles a glow at the vanishing point.
@fragment
fn fs_sky(v: FsIn) -> @location(0) vec4<f32> {
    let beat = u.a.y;
    let aspect = u.b.x;
    let ndc = vec2<f32>(v.uv.x * 2.0 - 1.0, 1.0 - v.uv.y * 2.0);
    if (u.e.x < 0.5) {
        let hy = u.c.z;
        let glow = mix(u.horizon.rgb, u.mid.rgb, 0.12 * beat);
        var col: vec3<f32>;
        if (ndc.y >= hy) {
            let t = clamp((ndc.y - hy) / max(1.0 - hy, 0.01), 0.0, 1.0);
            col = mix(glow, u.sky.rgb, pow(t, 0.55));
        } else {
            col = mix(glow, u.ground.rgb, clamp((hy - ndc.y) * 3.0, 0.0, 1.0));
        }
        let p = vec2<f32>(ndc.x * aspect, ndc.y - hy - 0.02);
        let r = length(p);
        let sr = 0.34 * (1.0 + 0.1 * beat);
        let sun = mix(u.mid.rgb, u.high.rgb, 0.55 + 0.45 * beat);
        // Bands cut through the lower half of the sun.
        let yy = p.y / sr;
        var cut = 1.0;
        if (yy < 0.1) {
            let band = fract((yy - u.a.x * 0.04) * 7.0);
            cut = step(0.18 + 0.45 * clamp(-yy, 0.0, 1.0), band);
        }
        let disc = (1.0 - smoothstep(sr - 0.004, sr + 0.004, r)) * cut;
        let halo = exp(-max(r - sr, 0.0) * 3.5) * (0.28 + 0.25 * beat);
        col = mix(col, sun, disc) + sun * halo * (1.0 - disc);
        return vec4<f32>(col, 1.0);
    }
    let r = length(vec2<f32>(ndc.x * aspect, ndc.y));
    let centre = u.horizon.rgb * (1.0 + 0.8 * beat + 0.6 * u.a.z);
    let col = mix(centre, u.sky.rgb, smoothstep(0.0, 1.1, r));
    return vec4<f32>(col, 1.0);
}

// ---------------------------------------------------------------- terrain

fn height_at(col: i32, row: i32) -> f32 {
    let rows = i32(u.c.x);
    let bands = i32(u.c.y);
    let cc = clamp(col, 0, i32(TERRAIN_COLS) - 1);
    let rr = clamp(row, 0, max(rows - 1, 0));
    let x = f32(cc) / f32(TERRAIN_COLS - 1u) * 2.0 - 1.0;
    // Mirrored: bass in the middle, treble at both edges.
    let b = abs(x) * f32(bands - 1);
    let b0 = i32(floor(b));
    let b1 = min(b0 + 1, bands - 1);
    let v = mix(textureLoad(hist, vec2<i32>(b0, rr), 0).r, textureLoad(hist, vec2<i32>(b1, rr), 0).r, fract(b));
    let edge = 1.0 - pow(abs(x), 6.0);
    return v * edge;
}

struct TOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) world: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) h: f32,
    @location(3) rowf: f32,
};

// A grid of TERRAIN_COLS x TERRAIN_ROWS points, two triangles per square,
// made from the vertex number alone.
@vertex
fn vs_terrain(@builtin(vertex_index) vi: u32) -> TOut {
    var corners = array<vec2<u32>, 6>(
        vec2<u32>(0u, 0u), vec2<u32>(1u, 0u), vec2<u32>(0u, 1u),
        vec2<u32>(0u, 1u), vec2<u32>(1u, 0u), vec2<u32>(1u, 1u),
    );
    let quad = vi / 6u;
    let k = corners[vi % 6u];
    let col = i32(quad % (TERRAIN_COLS - 1u) + k.x);
    let row = i32(quad / (TERRAIN_COLS - 1u) + k.y);
    let scale = u.f.y;
    let h = height_at(col, row);
    let dx = TERRAIN_HALF_WIDTH * 2.0 / f32(TERRAIN_COLS - 1u);
    let dz = TERRAIN_DEPTH / f32(TERRAIN_ROWS);
    let x = (f32(col) / f32(TERRAIN_COLS - 1u) * 2.0 - 1.0) * TERRAIN_HALF_WIDTH;
    let z = (f32(row) + u.b.w) * dz;
    let world = vec3<f32>(x, h * scale, z);
    let sx = (height_at(col + 1, row) - height_at(col - 1, row)) * scale / (2.0 * dx);
    let sz = (height_at(col, row + 1) - height_at(col, row - 1)) * scale / (2.0 * dz);
    var o: TOut;
    o.pos = u.view_proj * vec4<f32>(world, 1.0);
    o.world = world;
    o.normal = normalize(vec3<f32>(-sx, 1.0, -sz));
    o.h = h;
    o.rowf = f32(row);
    return o;
}

@fragment
fn fs_terrain(v: TOut) -> @location(0) vec4<f32> {
    let beat = u.a.y;
    let n = normalize(v.normal);
    let eye = vec3<f32>(u.e.z, u.e.w, u.f.x);
    let view = normalize(eye - v.world);
    // Lit from the sun on the horizon (behind the hills): rims glow.
    let light = normalize(vec3<f32>(0.0, 0.5, 1.0));
    let diffuse = max(dot(n, light), 0.0);
    let rim = pow(1.0 - max(dot(n, view), 0.0), 2.5);
    let hh = clamp(v.h, 0.0, 1.0);
    var base = mix(u.ground.rgb, u.low.rgb, smoothstep(0.0, 0.3, hh));
    base = mix(base, u.mid.rgb, smoothstep(0.3, 0.85, hh));
    var col = base * (0.3 + 0.7 * diffuse) + u.high.rgb * rim * (0.15 + 0.5 * hh);
    // A bright line along every row of history (the 2D version's ridges),
    // fading where the rows crowd together in the distance.
    let fw = max(fwidth(v.rowf), 0.0001);
    let d = abs(fract(v.rowf + 0.5) - 0.5);
    let crowd = 1.0 - smoothstep(0.25, 0.7, fw);
    let line = (1.0 - smoothstep(0.0, fw * 1.4, d)) * crowd * (0.3 + 0.7 * hh);
    let line_col = mix(u.mid.rgb, u.high.rgb, 0.35 + 0.6 * beat);
    col = col + line_col * line * 0.85;
    let fog = smoothstep(0.3, 1.0, v.world.z / TERRAIN_DEPTH);
    col = mix(col, u.horizon.rgb, fog);
    return vec4<f32>(col, 1.0);
}

// ---------------------------------------------------------------- particles

struct POut {
    @builtin(position) pos: vec4<f32>,
    // x: 0 at the tail, 1 at the head; y: -1..1 across.
    @location(0) local: vec2<f32>,
    @location(1) col: vec4<f32>,
};

// Each instance is one spark; where it is follows from its number and how
// far the field has travelled (no per-spark state).
@vertex
fn vs_particles(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> POut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, -1.0), vec2<f32>(1.0, -1.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, -1.0), vec2<f32>(1.0, 1.0),
    );
    let c = corners[vi % 6u];
    var p = vec2<f32>(rnd(ii * 4u + 1u) * 3.6 - 1.8, rnd(ii * 4u + 2u) * 3.6 - 1.8);
    let l = length(p);
    if (l < 0.15) {
        p = p / max(l, 0.001) * (0.15 + l);
    }
    let z = FAR * (1.0 - fract(rnd(ii * 4u + 3u) + u.b.y / FAR));
    let ang = u.b.z + z * 0.2;
    let q = vec2<f32>(p.x * cos(ang) - p.y * sin(ang), p.x * sin(ang) + p.y * cos(ang));
    let f = 1.1;
    let aspect = u.b.x;
    let vp = u.d.xy * 0.5;
    let zt = min(z + u.c.w, FAR);
    let head = vec2<f32>(q.x / z * f / aspect, q.y / z * f) * vp;
    let tail = vec2<f32>(q.x / zt * f / aspect, q.y / zt * f) * vp;
    var dir = head - tail;
    let len = length(dir);
    dir = select(vec2<f32>(1.0, 0.0), dir / max(len, 0.001), len > 0.5);
    let side = vec2<f32>(-dir.y, dir.x);
    let size = clamp(0.016 / z * f * vp.y, 1.0, 7.0);
    let along = mix(tail - dir * size * 0.5, head + dir * size * 0.5, c.x);
    let px = along + side * c.y * size * 0.5;
    var o: POut;
    o.pos = vec4<f32>(px / vp, 0.0, 1.0);
    o.local = c;
    let near = clamp((FAR - z) / 1.2, 0.0, 1.0) * clamp((z - 0.05) / 0.25, 0.0, 1.0);
    let tint = rnd(ii * 4u + 4u);
    var colour = mix(u.mid.rgb, u.high.rgb, tint / 0.9);
    if (tint > 0.9) {
        colour = u.spark.rgb;
    }
    colour = mix(colour, vec3<f32>(1.0), 0.35 * u.a.y);
    o.col = vec4<f32>(colour, 0.75 * near * (0.4 + 0.6 * near));
    return o;
}

@fragment
fn fs_particles(v: POut) -> @location(0) vec4<f32> {
    let across = exp(-v.local.y * v.local.y * 3.0);
    let along = smoothstep(0.0, 0.85, v.local.x);
    let a = across * along * v.col.a;
    return vec4<f32>(v.col.rgb * a, a);
}

// ---------------------------------------------------------------- liquid

// Feedback: each frame is the last one pulled slightly inwards, twisted and
// stirred, fading, with the audio drawn over it as a glowing ring.
@fragment
fn fs_liquid(v: FsIn) -> @location(0) vec4<f32> {
    let t = u.a.x;
    let beat = u.a.y;
    let energy = u.a.z;
    let live = u.a.w;
    let aspect = u.b.x;
    let mids = u.e.y;
    let p = (v.uv - 0.5) * vec2<f32>(aspect, 1.0);
    // Everything per frame is scaled to a 60 fps frame, so it moves the
    // same however fast the GPU draws.
    let k = clamp(u.f.z * 60.0, 0.25, 4.0);
    let zoom = 1.0 - (0.012 + 0.025 * beat) * k;
    let ang = (0.004 + 0.015 * mids) * k;
    var q = p * zoom;
    q = vec2<f32>(q.x * cos(ang) - q.y * sin(ang), q.x * sin(ang) + q.y * cos(ang));
    q = q + 0.0025 * k * (1.0 + 3.0 * energy) * vec2<f32>(sin(q.y * 7.0 + t * 0.9), cos(q.x * 6.0 - t * 1.1));
    let src = q / vec2<f32>(aspect, 1.0) + 0.5;
    var prev = textureSampleLevel(img, samp, src, 0.0).rgb;
    // Fade; the small step keeps 8-bit colours from never reaching black.
    prev = max(prev * pow(0.92, k) - vec3<f32>(1.5 / 255.0), vec3<f32>(0.0));
    let r = length(p);
    let th = atan2(p.y, p.x);
    let idx = i32(abs(th) / PI * 1023.0);
    let w = textureLoad(wave, vec2<i32>(idx, 0), 0).r;
    let radius = 0.17 + 0.09 * energy + 0.06 * beat + w * 0.16;
    let d = abs(r - radius);
    let core = exp(-d * d / 0.00001);
    let halo = exp(-d * d / 0.0004) * 0.12;
    let hue = 0.5 + 0.5 * sin(th * 3.0 + t * 0.7);
    let ink = mix(u.mid.rgb, u.spark.rgb, hue * 0.65) * (core + halo) * live;
    let col = min(prev + ink * 0.5 * k + u.high.rgb * core * beat * 0.3 * live, vec3<f32>(1.0));
    return vec4<f32>(col, 1.0);
}

// ---------------------------------------------------------------- composite

@fragment
fn fs_composite(v: FsIn) -> @location(0) vec4<f32> {
    var c = textureSampleLevel(img, samp, v.uv, 0.0).rgb;
    if (u.e.x > 1.5) {
        c = c + u.sky.rgb;
    }
    let p = v.uv - 0.5;
    c = c * (1.0 - 0.45 * dot(p, p));
    if (u.d.z > 0.5) {
        c = pow(c, vec3<f32>(2.2));
    }
    return vec4<f32>(c, 1.0);
}
