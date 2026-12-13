# Linux HEVC 4:4:4 through Vulkan Video

Parsec (WebRTC and lowlat) and Phaze use the same Linux Vulkan Video decoder and
presentation path. No NVDEC/CUDA, VPL or VA-API backend or production dependency
is added. The existing Chroma setting requests full chroma only when the selected
device reports the exact decode profile and original-surface format support.
Phaze retains its existing HEVC 8-bit negotiation; Parsec can also request 10-bit.

The OS-free format validation, crop units, capability selection and processing
names live in `src-native/src/video_format.rs`. Native Vulkan operations remain
Linux adapters. Initial connections, relay retries and additional display windows
carry the same selected chroma setting. Transport/routing/timers are unchanged.

The device queries Main/Main10 4:2:0 and Range Extensions 4:4:4 separately at each
bit depth, including original output/reference image formats. Support is not
inferred from a vendor, Vulkan version or NVDEC capability. Three-plane 8-bit or
10-bit images must be mutable and sampleable with the required usage. Unsupported
profiles remain unavailable; the existing 4:2:0 path remains usable.

The original decoded planes are sampled in the existing GPU color-conversion
pass. No intermediate decoded image, live CPU readback or additional media queue,
thread or timer is introduced. This is GPU-resident processing, not the project's
Zero copy mode. Driver/compositor copies and scanout remain unverified.

The pinned ash standard-video bindings do not model non-default HEVC range
extension coding tools. Those SPS/PPS tools remain explicitly rejected rather
than silently dropping their flags. The supported 4:4:4 subset uses profile 4,
matching 8/10-bit components, no separate-color-plane coding and no reordering.
Future support for other range tools requires compatible documented bindings.

## Validation and live test

Shared tests enumerate supported/rejected profile, chroma and depth combinations
and capability/request combinations. Linux tests adapt the existing MIT lowlat
4:4:4 SPS fixture (see `crates/video/fixtures/README.md`), preserve
native profile/chroma/depth and reject malformed metadata.

Isolated Vulkan dispatch fixtures exercise the production capability query for
all four HEVC layouts and H.264. They check exact profile/depth/chroma, streaming
usage, combined/distinct reference surfaces, driver errors, missing formats,
insufficient DPB capacity and non-mutable output rejection. These are driver
response tests, not evidence that a physical GPU supports a profile.

The required Linux coverage job also runs an isolated Mesa software-Vulkan test
which fills synthetic multi-planar images, imports their original plane views,
renders through the production shader and reads back only the synthetic output.
It uses the production binding layout, plane bindings and shader uniforms, and
checks 8/10-bit normalization, plane order, array layer selection and resource
retirement. Separate settings tests cover crop units, range and orientation.
This does not establish hardware video decode on an NVIDIA GPU.

For live testing, use a driver/GPU reporting the requested profile in the Linux
capability diagnostic. Select HEVC and Prefer 4:4:4, reconnect to each host
protocol, and check Connection stats for actual decoded 4:4:4 and the Vulkan
YUV444 conversion renderer. A host may still send 4:2:0. Exercise text/chroma
edges, additional outputs, reconnects, and Parsec 10-bit separately. Preserve the
working 4:2:0 regression test on both services. Do not equate negotiation with
successful decode or claim performance gains without measurements.

References:
- https://docs.vulkan.org/spec/latest/chapters/videocoding.html
- https://developer.nvidia.com/vulkan-driver
- https://docs.vulkan.org/refpages/latest/refpages/source/VkImageViewCreateInfo.html
- https://docs.vulkan.org/refpages/latest/refpages/source/VkImageMemoryBarrier.html
