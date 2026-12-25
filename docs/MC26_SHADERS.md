# Minecraft 26.3 core shaders on GLES

What changed in 26.3, which of it this layer can carry onto a GLES driver, which of it it
cannot, and how to capture the shader that fails on your device.

## What 26.3 changed

26.3 moved rendering onto `RenderPipelines` / renderpearl, and the core shaders lean harder on
GL 4.x semantics than any version before it. In practice that means three things for a
translation layer:

| Change | Consequence on GLES |
| --- | --- |
| Core shaders carry desktop GLSL (`#version 450 core` era) | everything goes through the desktop → GLSL ES translator, nothing is ES already |
| More of the frame is routed through pipelines that were written against desktop drivers | desktop drivers accept constructs GLSL ES rejects outright, and the rejection kills the whole program |
| A failing core shader aborts resource loading | one bad shader is a black screen or a stall, not a visible glitch |

The failure mode is not subtle: the program fails to compile, the pipeline is dropped, and
whatever that pipeline drew is simply missing.

## Compute shaders on GLES 3.1 and 3.2

This renderer used to reject every compute shader, even when the actual GLES context was
3.1 or 3.2 and had core compute support. A game that selected a compute pipeline from the
reported desktop-GL version then got a deliberately failed shader, which could leave later
rendering stages blank.

The translator now uses the **driver's actual GLES version**:

| Driver | Compute shader output |
| --- | --- |
| GLES 3.2 | `#version 320 es` |
| GLES 3.1 | `#version 310 es` |
| GLES 3.0 or older | rejected with a clear translation log; the renderer does not send an unsupported compute shader to the driver |

This handles the common desktop-GL compute shape (workgroup size, SSBOs, and built-in
`gl_GlobalInvocationID`) by translating the source dialect and preserving the compute-stage
layout. It does not turn ES 3.0 hardware into an ES 3.1 device, and it does not claim that all
GL 4.x compute extensions or every desktop compute feature exist on every mobile driver.
The GLES smoke test compiles a desktop GLSL 4.30 workgroup/SSBO fixture on Mesa GLES 3.2 and
3.1; Mali, Adreno and PowerVR device validation is still required.

## Integer `clamp` and explicit casts

The numeric compatibility pass must preserve the type chosen by an explicit constructor. For
example, `clamp(int(alpha * 255.0), 0, 255)` is an integer clamp even though the expression
inside `int(...)` is floating point; its bounds must stay integers. Conversely,
`clamp(float(channel), 0, 1)` is a float clamp and its integer literals must widen to floats
for GLSL ES. The translator now treats numeric constructors and known integer-returning calls
as type boundaries, and no longer mistakes an integer constructor argument for a declaration
of that argument's name. The translator now analyzes complete expressions instead of individual
lines, so multiline calls, nested operands, integer-returning functions and conditional branches
can be retargeted without widening integer arguments buried inside unrelated calls. When an
integer expression is required in a float context, it emits a value-preserving float/vector cast;
when only integer literals need promotion, it keeps them as readable floating-point literals.

Integer `mod` calls are rewritten to a collision-free generated helper because GLES has no
integer `mod` overload. The helper preserves signed floored-remainder behavior and uses only
integer arithmetic; its ES 1.00 form avoids unsigned types and the integer remainder operator,
while ES 3.00 can include unsigned overloads. Float `mod` calls stay on the driver builtin.

The provided renderer log reports repeated `clamp` overload and float-to-int assignment errors,
but contains no shader source or translated dump to identify the exact expression. Regression
tests pin both integer- and float-clamp cases; if the device still reports these errors after
this fix, capture the failing shader pair using `RENDERER_DUMP_SHADER_DIR` below.

## Output arrays indexed at run time — fixed

26.3's OIT (order-independent transparency) shader declares its coefficient attachments as one
array and picks the attachment while it runs:

```glsl
layout(location = 0) out vec4 coeff[OIT_COEFF_ATTACHMENT_COUNT][4];
...
coeff[attachmentIndex][i] = ...;
```

Desktop GL compiles that. GLSL ES does not, for two separate reasons, and the errors are
different:

```
S0015: Outputs declared as arrays may only be indexed by a constant integral expression
error: fragment shader output cannot have an array of arrays
```

The first is the run-time index. The second is the shape: an array of arrays cannot be a
fragment output at all, whatever indexes it. Adreno and Mali report the first; Mesa reports the
second for the shape, and the same message with `vertex shader` for a vertex output. Every
pipeline routed through OIT — text, item, entity, clouds, block, particle — dies with it, which
is the 26.3 black screen.

This layer rewrites it. The array keeps its name and its values but stops being an output:

```glsl
vec4 coeff[2][4];                              // an ordinary global, index it as you like
layout(location = 0) out vec4 rustgl_out_coeff_0;   // one scalar output per element,
layout(location = 1) out vec4 rustgl_out_coeff_1;   // holding the locations the array had
...
// at the end of main(), and before any early return:
rustgl_out_coeff_0 = coeff[0][0]; rustgl_out_coeff_1 = coeff[0][1]; ...
```

Generated names sanitize leading and repeated underscores in the original output identifier.
Some 26.3 shader names begin with `_`; concatenating that name directly after `rustgl_out_`
would produce a GLSL ES-invalid identifier containing `__`.

A run-time index into an ordinary array is legal in GLSL ES, and every write to an output now
carries a constant index, which is exactly what the driver could not prove before. Locations
are preserved: OpenGL numbers the elements of an output array consecutively with the last index
varying fastest, and that is the order the scalar outputs take.

It fires when either trigger is present, and otherwise leaves the shader alone:

* the array is indexed by anything that is not a literal, or
* the declaration is an array of arrays.

It does not fire on a plain one-dimensional output array indexed with constants, which GLSL ES
accepts and which therefore needs no rewriting.

### What it deliberately does not do

**Vertex stages are left alone**, even though GLSL ES rejects an array of arrays there too.
The substituted outputs are new names, and a vertex output is matched by name by the fragment
stage: renaming one side silently breaks the link. Fixing a vertex stage needs a pass that can
rename both stages of the same program at once, and this layer sees one shader at a time.

**A computed size or location is left alone.** If the declaration's dimensions or its
`layout(location = ...)` cannot be read as an integer — a macro that expands to an expression
rather than a number, say — the shader is passed through untouched rather than half-rewritten.
The same applies to more than 32 elements, a `main()` it cannot find, and a generated name that
the shader already uses.

Every one of those is the behaviour of the build before this one: a shader that still fails to
compile tells you so in the log instead of rendering something wrong.

## Triage: capture the shader that fails

Set `RENDERER_DUMP_SHADER_DIR` and every shader the game hands over is written twice:

```
RENDERER_DUMP_SHADER_DIR=/sdcard/rustgl
```

| File | Contents |
| --- | --- |
| `<id>.src` | what the game gave us, before translation |
| `<id>.translated` | what we handed the driver |

A compile failure is logged with the same id:

```
[GLCompat] compile failed shader=22: 0:14(1): error: fragment shader output cannot have an array of arrays
```

So the pair to send is the log line and the two files for that id. `RENDERER_TRACE_GL=1` adds
the GL calls around it, and `RENDERER_GL_VERSION=33|43|45` forces a different claimed version
if you suspect the driver is being asked for more than it has.

## Verification

The GLES smoke test in CI compiles every shader fixture on a real driver (Mesa, surfaceless
EGL). The four 26.3 fixtures are:

| Fixture | Shape | Expected |
| --- | --- | --- |
| `OIT_ADD_TRANSMITTANCE_FSH_26_3` | array of arrays, run-time index | rewritten, compiles |
| `OIT_ARRAY_OF_ARRAYS_FSH_26_3` | array of arrays, constant index | rewritten, compiles |
| `OIT_CONSTANT_INDEX_FSH_26_3` | one dimension, constant index | untouched, compiles |
| `OIT_UNDERSCORE_OUTPUT_FSH_26_3` | array of arrays, leading-underscore name | legalized with a valid scalar identifier |

That is a driver compiling the rewritten output, not a text assertion. It is one driver, on one
implementation of GLSL ES; Adreno and Mali enforce the same rules with different words, and the
only way to confirm those is on the device.

The shader translation cache key includes the measured GLES version, not only texture-buffer support, so a translation produced for one GLES tier cannot be reused for another.
