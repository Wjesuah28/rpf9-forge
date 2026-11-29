#version 450

layout(push_constant) uniform Frame {
    uint shader_iters;
} frame;
layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;

void main() {
    vec2 value = uv;
    for (uint i = 0; i < frame.shader_iters; ++i) {
        value = fract(value.yx * vec2(1.317, 1.907) + uv * 0.413);
    }
    color = vec4(value, 0.25 + value.x * 0.5, 1.0);
}
