"""Generate the embedded Wii Recomp clear shaders from the pinned runtime source."""

import argparse
import ast
from pathlib import Path
import re
import struct
import subprocess
import tempfile


def read_glsl(source, name):
    lines = []
    for line in source.split("const " + name + " =", 1)[1].splitlines()[1:]:
        literal = re.match(r'\s*("(?:[^"\\]|\\.)*")', line)
        if not literal:
            raise ValueError(f"Unexpected GLSL source for {name}")
        lines.append(ast.literal_eval(literal[1]))
        if line[literal.end():].lstrip().startswith(";"):
            return "".join(lines)
    raise ValueError(f"Unterminated GLSL source for {name}")


def source_hash(data, stage):
    value = 14695981039346656037
    for byte in data:
        value = ((value ^ byte) * 1099511628211) & ((1 << 64) - 1)
    return (value ^ (stage + 1)) or 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runtime", type=Path, help="Wii Recomp recomp/runtime directory")
    parser.add_argument("output", type=Path)
    parser.add_argument("--glslc", default="glslc")
    parser.add_argument("--spirv-val", default="spirv-val")
    args = parser.parse_args()
    source = (args.runtime / "gx_vulkan.c").read_text(encoding="utf-8")
    pipeline = (args.runtime / "gx_vulkan_pipeline.c").read_text(encoding="utf-8")
    prefix = read_glsl(pipeline, "prefix")
    result = ["// Built-in clear shaders from gx_vulkan.c, compiled for Vulkan 1.1 with glslc."]
    with tempfile.TemporaryDirectory() as scratch:
        for index, stage in enumerate(("vertex", "fragment")):
            name = f"clear_{stage}"
            text = read_glsl(source, f"{name}_source")
            variants = [(prefix + "#define GX_NO_DUAL_SOURCE\n" + text).encode(),
                        (prefix + text).encode()]
            compiled = []
            glsl = Path(scratch) / f"{name}.glsl"
            spirv = glsl.with_suffix(".spv")
            for variant in variants:
                glsl.write_bytes(variant)
                subprocess.run([args.glslc, "--target-env=vulkan1.1", f"-fshader-stage={stage}",
                                str(glsl), "-o", str(spirv)], check=True)
                subprocess.run([args.spirv_val, "--target-env", "vulkan1.1", str(spirv)], check=True)
                compiled.append(spirv.read_bytes())
            if compiled[0] != compiled[1]:
                raise ValueError(f"{name} needs separate modules for dual-source modes")
            hashes = ", ".join(f"0x{source_hash(variant, index):016x}ull" for variant in variants)
            result.append(f"static const uint64_t {name}_hashes[2] = {{{hashes}}};")
            result.append(f"static const uint32_t {name}_spirv[] = {{")
            words = struct.unpack(f"<{len(compiled[0]) // 4}I", compiled[0])
            for start in range(0, len(words), 6):
                result.append("  " + ", ".join(f"0x{word:08x}" for word in words[start:start + 6]) + ",")
            result.extend(("};", ""))
    args.output.write_text("\n".join(result).rstrip() + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
