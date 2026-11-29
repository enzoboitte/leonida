//! Root signatures in D3D12's serialized form (a DXBC container with one
//! `RTS0` part), written and read by us, for hosts without `d3d12.dll`.
//! The layout is the one the D3D12 runtime writes: a header, the parameter
//! headers, then each parameter's body, ranges and static samplers, every
//! offset counted from the start of the part.

use std::ffi::c_void;

use super::root::{Desc, VersionedDesc};

/// `D3D_ROOT_SIGNATURE_VERSION_1_0`, `_1_1` and `_1_2`.
pub const V1_0: u32 = 1;
pub const V1_1: u32 = 2;
pub const V1_2: u32 = 3;

const TABLE: u32 = 0;
const CONSTANTS: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Range {
    pub kind: u32,
    pub count: u32,
    pub base: u32,
    pub space: u32,
    /// Version 1.1 and later.
    pub flags: u32,
    pub offset: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    Table(Vec<Range>),
    Constants {
        register: u32,
        space: u32,
        count: u32,
    },
    /// A root CBV, SRV or UAV; `flags` from version 1.1.
    Descriptor {
        register: u32,
        space: u32,
        flags: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parameter {
    pub kind: u32,
    pub visibility: u32,
    pub body: Body,
}

/// A root signature in any version, owned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub version: u32,
    pub parameters: Vec<Parameter>,
    /// `D3D12_STATIC_SAMPLER_DESC` as 13 words, then version 1.2's flags.
    pub samplers: Vec<[u32; 14]>,
    pub flags: u32,
}

fn words<const N: usize>(at: *const u8) -> [u32; N] {
    // SAFETY: the caller's description holds `N` words here.
    std::array::from_fn(|i| unsafe { at.cast::<u32>().add(i).read_unaligned() })
}

impl Layout {
    /// Reads a description laid out as D3D12's, in `version`.
    ///
    /// # Safety
    /// `desc` and what it points to are valid for that version.
    pub unsafe fn read(version: u32, desc: &Desc) -> Result<Layout, String> {
        if !(V1_0..=V1_2).contains(&version) {
            return Err(format!("root signature version {version}"));
        }
        let wide = version >= V1_1;
        let mut parameters = Vec::with_capacity(desc.parameter_count as usize);
        let base = desc.parameters.cast::<u8>();
        for i in 0..desc.parameter_count as usize {
            // D3D12_ROOT_PARAMETER(1): type, a 16-byte union at 8, visibility at 24.
            // SAFETY: the caller's description holds `parameter_count` of them.
            let p = unsafe { base.add(32 * i) };
            let [kind] = words::<1>(p);
            // SAFETY: within the parameter.
            let union = unsafe { p.add(8) };
            // SAFETY: within the parameter.
            let [visibility] = words::<1>(unsafe { p.add(24) });
            let body = match kind {
                TABLE => {
                    let [count] = words::<1>(union);
                    // SAFETY: the union's pointer to the ranges.
                    let ranges = unsafe { union.add(8).cast::<*const u8>().read_unaligned() };
                    let size = if wide { 24 } else { 20 };
                    let ranges = (0..count as usize)
                        .map(|r| {
                            // SAFETY: the table holds `count` ranges.
                            let r = unsafe { ranges.add(size * r) };
                            if wide {
                                let [kind, count, base, space, flags, offset] = words(r);
                                Range {
                                    kind,
                                    count,
                                    base,
                                    space,
                                    flags,
                                    offset,
                                }
                            } else {
                                let [kind, count, base, space, offset] = words(r);
                                Range {
                                    kind,
                                    count,
                                    base,
                                    space,
                                    flags: 0,
                                    offset,
                                }
                            }
                        })
                        .collect();
                    Body::Table(ranges)
                }
                CONSTANTS => {
                    let [register, space, count] = words(union);
                    Body::Constants {
                        register,
                        space,
                        count,
                    }
                }
                2..=4 => {
                    let [register, space, flags] = words(union);
                    let flags = if wide { flags } else { 0 };
                    Body::Descriptor {
                        register,
                        space,
                        flags,
                    }
                }
                _ => return Err(format!("root parameter type {kind}")),
            };
            parameters.push(Parameter {
                kind,
                visibility,
                body,
            });
        }
        let size = if version >= V1_2 { 56 } else { 52 };
        let samplers = (0..desc.sampler_count as usize)
            .map(|i| {
                // SAFETY: the description holds `sampler_count` samplers.
                let s = unsafe { desc.samplers.cast::<u8>().add(size * i) };
                let mut w = [0; 14];
                if version >= V1_2 {
                    w = words(s);
                } else {
                    w[..13].copy_from_slice(&words::<13>(s));
                }
                w
            })
            .collect();
        Ok(Layout {
            version,
            parameters,
            samplers,
            flags: desc.flags,
        })
    }

    /// The serialized form, a DXBC container.
    pub fn encode(&self) -> Vec<u8> {
        let wide = self.version >= V1_1;
        let mut out: Vec<u32> = vec![
            self.version,
            self.parameters.len() as u32,
            24,
            self.samplers.len() as u32,
            0,
            self.flags,
        ];
        let headers = out.len();
        out.resize(headers + 3 * self.parameters.len(), 0);
        for (i, p) in self.parameters.iter().enumerate() {
            let at = 4 * out.len() as u32;
            out[headers + 3 * i..][..3].copy_from_slice(&[p.kind, p.visibility, at]);
            match &p.body {
                Body::Table(ranges) => {
                    out.extend([ranges.len() as u32, at + 8]);
                    for r in ranges {
                        out.extend([r.kind, r.count, r.base, r.space]);
                        if wide {
                            out.push(r.flags);
                        }
                        out.push(r.offset);
                    }
                }
                &Body::Constants {
                    register,
                    space,
                    count,
                } => out.extend([register, space, count]),
                &Body::Descriptor {
                    register,
                    space,
                    flags,
                } => {
                    out.extend([register, space]);
                    if wide {
                        out.push(flags);
                    }
                }
            }
        }
        out[4] = 4 * out.len() as u32;
        let take = if self.version >= V1_2 { 14 } else { 13 };
        for s in &self.samplers {
            out.extend(&s[..take]);
        }
        let bytes: Vec<u8> = out.iter().flat_map(|w| w.to_le_bytes()).collect();
        leonida_shader::emit::container_of(&[(b"RTS0", &bytes)])
    }

    /// Reads a serialized root signature: a DXBC container with an `RTS0`
    /// part, or a bare part.
    pub fn decode(blob: &[u8]) -> Result<Layout, String> {
        use leonida_shader::dxbc::{Container, FourCC};
        let part = if blob.starts_with(b"DXBC") {
            let c = Container::parse(blob).map_err(|e| e.to_string())?;
            c.part(FourCC::RTS0).ok_or("no RTS0 part")?.data
        } else {
            blob
        };
        let word = |at: u32| -> Result<u32, String> {
            let at = at as usize;
            part.get(at..at + 4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap_or_default()))
                .ok_or_else(|| format!("root signature cut short at {at}"))
        };
        let [version, count, headers, samplers, sampler_at, flags] =
            [0, 4, 8, 12, 16, 20].map(&word);
        let version = version?;
        if !(V1_0..=V1_2).contains(&version) {
            return Err(format!("root signature version {version}"));
        }
        let wide = version >= V1_1;
        let mut parameters = Vec::new();
        let (headers, sampler_at) = (headers?, sampler_at?);
        for i in 0..count? {
            let h = headers + 12 * i;
            let (kind, visibility, at) = (word(h)?, word(h + 4)?, word(h + 8)?);
            let body = match kind {
                TABLE => {
                    let (n, ranges) = (word(at)?, word(at + 4)?);
                    let size = if wide { 24 } else { 20 };
                    let mut list = Vec::with_capacity(n.min(4096) as usize);
                    for r in 0..n {
                        let r = ranges + size * r;
                        let w = |k: u32| word(r + 4 * k);
                        list.push(Range {
                            kind: w(0)?,
                            count: w(1)?,
                            base: w(2)?,
                            space: w(3)?,
                            flags: if wide { w(4)? } else { 0 },
                            offset: w(if wide { 5 } else { 4 })?,
                        });
                    }
                    Body::Table(list)
                }
                CONSTANTS => Body::Constants {
                    register: word(at)?,
                    space: word(at + 4)?,
                    count: word(at + 8)?,
                },
                2..=4 => Body::Descriptor {
                    register: word(at)?,
                    space: word(at + 4)?,
                    flags: if wide { word(at + 8)? } else { 0 },
                },
                _ => return Err(format!("root parameter type {kind}")),
            };
            parameters.push(Parameter {
                kind,
                visibility,
                body,
            });
        }
        let take = if version >= V1_2 { 14 } else { 13 };
        let mut list = Vec::new();
        for s in 0..samplers? {
            let mut w = [0; 14];
            for (k, w) in w.iter_mut().enumerate().take(take) {
                *w = word(sampler_at + 4 * (take as u32 * s + k as u32))?;
            }
            list.push(w);
        }
        Ok(Layout {
            version,
            parameters,
            samplers: list,
            flags: flags?,
        })
    }

    /// The description in D3D12's memory layout at `version`, for a
    /// deserializer to hand out or a converter to read.
    pub fn native(&self, version: u32) -> Native {
        let wide = version >= V1_1;
        let mut ranges: Vec<Vec<u32>> = Vec::new();
        let mut parameters = vec![[0u32; 8]; self.parameters.len()];
        for (p, out) in self.parameters.iter().zip(&mut parameters) {
            out[0] = p.kind;
            out[6] = p.visibility;
            match &p.body {
                Body::Table(list) => {
                    out[2] = list.len() as u32;
                    let mut w = Vec::new();
                    for r in list {
                        w.extend([r.kind, r.count, r.base, r.space]);
                        if wide {
                            w.push(r.flags);
                        }
                        w.push(r.offset);
                    }
                    ranges.push(w);
                }
                &Body::Constants {
                    register,
                    space,
                    count,
                } => out[2..5].copy_from_slice(&[register, space, count]),
                &Body::Descriptor {
                    register,
                    space,
                    flags,
                } => out[2..5].copy_from_slice(&[register, space, if wide { flags } else { 0 }]),
            }
        }
        let take = if version >= V1_2 { 14 } else { 13 };
        let samplers: Vec<u32> = self
            .samplers
            .iter()
            .flat_map(|s| s[..take].to_vec())
            .collect();
        let mut native = Native {
            parameters,
            ranges,
            samplers,
            desc: VersionedDesc {
                version,
                desc: Desc {
                    parameter_count: self.parameters.len() as u32,
                    parameters: std::ptr::null(),
                    sampler_count: self.samplers.len() as u32,
                    samplers: std::ptr::null(),
                    flags: self.flags,
                },
            },
        };
        // The ranges' addresses go in each table's union (bytes 16..24).
        let mut next = native.ranges.iter();
        for (p, out) in self.parameters.iter().zip(&mut native.parameters) {
            if matches!(p.body, Body::Table(_))
                && let Some(r) = next.next()
            {
                let address = (r.as_ptr() as u64).to_le_bytes();
                out[4] = u32::from_le_bytes(address[..4].try_into().unwrap_or_default());
                out[5] = u32::from_le_bytes(address[4..].try_into().unwrap_or_default());
            }
        }
        native.desc.desc.parameters = native.parameters.as_ptr().cast::<c_void>();
        native.desc.desc.samplers = native.samplers.as_ptr().cast::<c_void>();
        native
    }
}

/// A description in D3D12's memory layout, pointing into its own storage
/// (heap allocations, so moving it keeps the pointers good).
pub struct Native {
    parameters: Vec<[u32; 8]>,
    ranges: Vec<Vec<u32>>,
    samplers: Vec<u32>,
    pub desc: VersionedDesc,
}

// SAFETY: the pointers are into storage the value owns and never changes.
unsafe impl Send for Native {}
unsafe impl Sync for Native {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Layout {
        let range = |kind, base| Range {
            kind,
            count: 4,
            base,
            space: 0,
            flags: 0,
            offset: !0,
        };
        Layout {
            version: V1_1,
            parameters: vec![
                Parameter {
                    kind: CONSTANTS,
                    visibility: 0,
                    body: Body::Constants {
                        register: 0,
                        space: 0,
                        count: 16,
                    },
                },
                Parameter {
                    kind: TABLE,
                    visibility: 5,
                    body: Body::Table(vec![range(0, 0), range(1, 2)]),
                },
                Parameter {
                    kind: 2,
                    visibility: 0,
                    body: Body::Descriptor {
                        register: 1,
                        space: 0,
                        flags: 2,
                    },
                },
            ],
            samplers: vec![[21, 1, 1, 1, 0, 16, 1, 0, 0, 0x7f7f_ffff, 0, 0, 0, 0]],
            flags: 1,
        }
    }

    #[test]
    fn serialized_layouts_read_back() {
        let layout = sample();
        let blob = layout.encode();
        assert_eq!(&blob[..4], b"DXBC");
        assert_eq!(Layout::decode(&blob).unwrap(), layout);
    }

    #[test]
    fn version_1_0_has_no_flags() {
        let mut layout = sample();
        layout.version = V1_0;
        let back = Layout::decode(&layout.encode()).unwrap();
        let Body::Descriptor { flags, .. } = back.parameters[2].body else {
            panic!()
        };
        assert_eq!(flags, 0);
        assert_eq!(back.parameters[1], layout.parameters[1]);
    }

    #[test]
    fn native_descriptions_read_as_the_layout() {
        let layout = sample();
        let native = layout.native(V1_1);
        // SAFETY: `native` holds a version 1.1 description.
        let read = unsafe { Layout::read(V1_1, &native.desc.desc) }.unwrap();
        assert_eq!(read, layout);
    }

    #[test]
    fn short_blobs_are_refused() {
        let blob = sample().encode();
        assert!(Layout::decode(&blob[..blob.len() - 8]).is_err());
    }
}
