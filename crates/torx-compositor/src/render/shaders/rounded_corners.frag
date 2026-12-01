#version 100
// Rounded-corner mask for window content. Uses smithay's custom texture
// shader template (tex, alpha, v_coords plus the define marker line) and
// multiplies the sampled colour by the coverage of a rounded rectangle.

//_DEFINES

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif

#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform vec2 size;   // element size in physical pixels
uniform vec4 radii;  // top-left, top-right, bottom-right, bottom-left (physical px)
uniform float y_inv; // 1.0 when the client texture is y-inverted (GL clients)

float coverage(vec2 p) {
    float r;
    if (p.x < size.x * 0.5) {
        r = (p.y < size.y * 0.5) ? radii.x : radii.w;
    } else {
        r = (p.y < size.y * 0.5) ? radii.y : radii.z;
    }
    // Signed distance to a rounded box; 0.5px smoothing = anti-aliased edge.
    vec2 q = abs(p - size * 0.5) - (size * 0.5 - vec2(r));
    float sdf = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
    return clamp(0.5 - sdf, 0.0, 1.0);
}

void main() {
    vec2 uv = v_coords;
    if (y_inv > 0.5) {
        uv.y = 1.0 - uv.y;
    }
    vec4 color = texture2D(tex, v_coords);

#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0);
#endif

    color = color * coverage(uv * size) * alpha;

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
