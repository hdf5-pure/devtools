use std::collections::{BTreeMap, HashSet};
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::path::{Path, PathBuf};
use std::ptr;

use er::{Er, ErContextExt as _, ErResult};
use libhdf5::sync;
use libhdf5::types::{FloatSize, TypeDescriptor};
use libhdf5::{
    Attribute, Dataset, Dataspace, Datatype, Error as Hdf5Error, Extents, File, Group, H5Type,
    IndexType, IterationOrder, LinkType, Location, LocationType, Result as Hdf5Result,
};
use libhdf5_sys::h5a;
use libhdf5_sys::h5d;
use libhdf5_sys::h5i::hid_t;
use libhdf5_sys::h5p::H5P_DEFAULT;
use libhdf5_sys::h5s::H5S_ALL;
use libhdf5_sys::h5t::{self, H5T_class_t, H5T_cset_t, H5T_str_t};

use crate::manifest::{
    self, AttributeEntry, AttributeManifestValue, DatasetContent, DatasetEntry, DatatypeClass,
    Manifest, ProbeLimits, SkipReason,
};
use crate::sweep::{ManifestOracle, OracleOutcome};

const H5T_COMPLEX_CLASS: c_int = 11;

#[derive(Clone, Eq, Er, PartialEq)]
pub enum NativeManifestError {
    Open { path: PathBuf },
    Walk { path: PathBuf },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Libhdf5Oracle {
    limits: ProbeLimits,
}

impl ManifestOracle for Libhdf5Oracle {
    fn probe_manifest(&self, path: &Path) -> OracleOutcome {
        match collect_manifest(path, self.limits) {
            Ok(manifest) => OracleOutcome::Ok(manifest),
            Err(err) => OracleOutcome::Error(err.er_report()),
        }
    }
}

pub fn collect_manifest(
    path: &Path,
    limits: ProbeLimits,
) -> ErResult<Manifest, NativeManifestError> {
    libhdf5::silence_errors(true);
    sync::sync(|| {
        let file = File::open(path).er(|| NativeManifestError::open(path))?;
        let mut state = WalkState {
            limits,
            ..WalkState::default()
        };
        state
            .walk(file.group("/").er(|| NativeManifestError::walk(path))?)
            .er(|| NativeManifestError::walk(path))?;
        Ok(state.manifest)
    })
}

#[derive(Default)]
struct WalkState {
    limits: ProbeLimits,
    groups: usize,
    datasets: usize,
    bytes_read: u64,
    truncated: bool,
    manifest: Manifest,
}

impl WalkState {
    fn walk(&mut self, root: Group) -> Hdf5Result<()> {
        let mut visited = HashSet::from(["/".to_owned()]);
        let mut stack = vec![("/".to_owned(), root, 0usize)];
        while let Some((path, group, depth)) = stack.pop() {
            if self.groups >= self.limits.max_groups {
                self.truncated = true;
                break;
            }
            self.groups += 1;
            self.manifest.groups.insert(path.clone());
            self.collect_attributes(&path, &group)?;

            let (mut datasets, mut subgroups) = (Vec::new(), Vec::new());
            for (link_name, info) in group.links(IndexType::Name, IterationOrder::Native)? {
                if info.link_type != LinkType::Hard {
                    continue;
                }
                match group.loc_info_by_name(&link_name)?.loc_type {
                    LocationType::Group => subgroups.push(link_name),
                    LocationType::Dataset => datasets.push(link_name),
                    LocationType::NamedDatatype => drop(group.committed_datatype(&link_name)?),
                    _ => {}
                }
            }
            datasets.sort();
            for dataset_name in datasets {
                let dpath = join_object_path(&path, &dataset_name);
                if !visited.insert(dpath.clone()) {
                    continue;
                }
                if self.datasets >= self.limits.max_datasets {
                    self.truncated = true;
                    break;
                }
                self.datasets += 1;
                self.collect_dataset(&dpath, &group.dataset(&dataset_name)?)?;
            }
            if depth >= self.limits.max_depth {
                self.truncated |= !subgroups.is_empty();
                continue;
            }
            subgroups.sort_by(|left, right| right.cmp(left));
            for group_name in subgroups {
                let child = join_object_path(&path, &group_name);
                if visited.insert(child.clone()) {
                    stack.push((child, group.group(&group_name)?, depth + 1));
                }
            }
        }
        self.manifest.truncated = self.truncated;
        Ok(())
    }

    fn collect_attributes(&mut self, path: &str, loc: &Location) -> Hdf5Result<()> {
        let mut names = loc.attr_names()?;
        names.sort();
        let mut entries = BTreeMap::new();
        for (index, attr_name) in names.into_iter().enumerate() {
            if index >= self.limits.max_attributes_per_object {
                self.truncated = true;
                break;
            }
            let attr = loc.attr(&attr_name)?;
            let (space, dtype) = (attr.space()?, attr.dtype()?);
            let (shape, npoints) = inspect_dataspace(&space)?;
            let datatype_class = classify_datatype(dtype.id())?;
            let value = read_attribute_value(&attr, &dtype, &space, datatype_class, npoints)?;
            entries.insert(
                attr_name,
                AttributeEntry {
                    shape,
                    datatype_class,
                    value,
                },
            );
        }
        if !entries.is_empty() {
            self.manifest.attributes.insert(path.to_owned(), entries);
        }
        Ok(())
    }

    fn collect_dataset(&mut self, path: &str, dset: &Dataset) -> Hdf5Result<()> {
        let (space, dtype) = (dset.space()?, dset.dtype()?);
        let (shape, npoints) = inspect_dataspace(&space)?;
        let stored_size = datatype_size(&dtype)?;
        self.collect_attributes(path, dset)?;

        let datatype_class = classify_datatype(dtype.id())?;
        let has_vlen = contains_variable_length(&dtype)?;
        let (logical_bytes, content) = if datatype_class == DatatypeClass::VlenString {
            let cap = self
                .limits
                .max_dataset_bytes
                .min(self.limits.max_total_bytes.saturating_sub(self.bytes_read));
            let max_el = u64::try_from(self.limits.max_vlen_elements).unwrap_or(u64::MAX);
            let vals = if npoints <= max_el {
                let count = usize::try_from(npoints)
                    .map_err(|err| Hdf5Error::from(format!("vlen count overflow: {err}")))?;
                read_vlen_strings(&dtype, &space, count, Some(cap), |mem_id, buf| {
                    // SAFETY: `collect_manifest` holds the HDF5 lock, `dset` and `mem_id` are
                    // live, and `buf` holds `count` pointer slots matching `space`.
                    unsafe { h5d::H5Dread(dset.id(), mem_id, H5S_ALL, H5S_ALL, H5P_DEFAULT, buf) }
                })?
            } else {
                None
            };
            match vals {
                Some(values) => {
                    self.bytes_read = self
                        .bytes_read
                        .saturating_add(values.iter().map(|s| s.len() as u64).sum());
                    (None, DatasetContent::VlenStrings { values })
                }
                None => (
                    None,
                    DatasetContent::Skipped {
                        reason: SkipReason::ExceedsReadCap,
                    },
                ),
            }
        } else if has_vlen {
            (
                None,
                DatasetContent::Skipped {
                    reason: SkipReason::VlenSequence,
                },
            )
        } else {
            self.read_fixed_dataset(dset, &dtype, npoints, stored_size)?
        };
        self.manifest.datasets.insert(
            path.to_owned(),
            DatasetEntry {
                shape,
                datatype_class,
                element_size: (!has_vlen).then_some(stored_size),
                logical_bytes,
                content,
            },
        );
        Ok(())
    }

    fn read_fixed_dataset(
        &mut self,
        dset: &Dataset,
        dtype: &Datatype,
        npoints: u64,
        stored_size: u64,
    ) -> Hdf5Result<(Option<u64>, DatasetContent)> {
        let computed = npoints.checked_mul(stored_size);
        let over_cap = computed.is_some_and(|b| {
            b > self.limits.max_dataset_bytes
                || self.bytes_read.saturating_add(b) > self.limits.max_total_bytes
        });
        if over_cap {
            return Ok((
                computed,
                DatasetContent::Skipped {
                    reason: SkipReason::ExceedsReadCap,
                },
            ));
        }
        let byte_len = computed.ok_or("dataset byte size overflow")?;
        let len = usize::try_from(byte_len)
            .map_err(|err| Hdf5Error::from(format!("dataset length overflow: {err}")))?;
        let (mut raw, mut sentinel) = (vec![0u8; len], 0u8);
        let ptr = if raw.is_empty() {
            &raw mut sentinel
        } else {
            raw.as_mut_ptr()
        }
        .cast();
        // SAFETY: `collect_manifest` holds the HDF5 lock, `dset` and `dtype` are live, and `ptr`
        // points to `len` writable bytes (or a valid dummy byte when empty).
        if unsafe { h5d::H5Dread(dset.id(), dtype.id(), H5S_ALL, H5S_ALL, H5P_DEFAULT, ptr) } < 0 {
            return Err(Hdf5Error::from("H5Dread failed"));
        }
        self.bytes_read = self.bytes_read.saturating_add(byte_len);
        Ok((
            Some(byte_len),
            DatasetContent::Raw {
                len: byte_len,
                digest: manifest::fnv1a_128_hex(&raw),
            },
        ))
    }
}

fn join_object_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

fn read_attribute_value(
    attr: &Attribute,
    dtype: &Datatype,
    space: &Dataspace,
    datatype_class: DatatypeClass,
    npoints: u64,
) -> Hdf5Result<AttributeManifestValue> {
    if !matches!(
        datatype_class,
        DatatypeClass::FixedPoint
            | DatatypeClass::FloatingPoint
            | DatatypeClass::String
            | DatatypeClass::VlenString
    ) {
        return Ok(AttributeManifestValue::Opaque);
    }
    let count = usize::try_from(npoints)
        .map_err(|err| Hdf5Error::from(format!("attribute count overflow: {err}")))?;
    let Ok(desc) = dtype.to_descriptor() else {
        return Ok(AttributeManifestValue::Opaque);
    };
    Ok(match desc {
        TypeDescriptor::Integer(_) => AttributeManifestValue::Signed(read_attr_vec(attr, count)?),
        TypeDescriptor::Unsigned(_) => {
            AttributeManifestValue::Unsigned(read_attr_vec(attr, count)?)
        }
        TypeDescriptor::Float(FloatSize::U4 | FloatSize::U8) => AttributeManifestValue::FloatBits(
            read_attr_vec::<f64>(attr, count)?
                .into_iter()
                .map(manifest::canonical_f64_bits)
                .collect(),
        ),
        TypeDescriptor::VarLenAscii | TypeDescriptor::VarLenUnicode => {
            AttributeManifestValue::Strings(
                read_vlen_strings(dtype, space, count, None, |mem_id, buf| {
                    // SAFETY: `collect_manifest` holds the HDF5 lock, `attr` and `mem_id` are live,
                    // and `buf` holds `count` pointer slots matching `space`.
                    unsafe { h5a::H5Aread(attr.id(), mem_id, buf) }
                })?
                .unwrap_or_default(),
            )
        }
        TypeDescriptor::FixedAscii(elem) | TypeDescriptor::FixedUnicode(elem) => {
            AttributeManifestValue::Strings(read_fixed_strings(attr, dtype, count, elem)?)
        }
        _ => AttributeManifestValue::Opaque,
    })
}

fn read_attr_vec<T: H5Type>(attr: &Attribute, count: usize) -> Hdf5Result<Vec<T>> {
    if count == 0 {
        Ok(Vec::new())
    } else {
        attr.read_raw()
    }
}

fn read_fixed_strings(
    attr: &Attribute,
    dtype: &Datatype,
    count: usize,
    elem: usize,
) -> Hdf5Result<Vec<String>> {
    if elem == 0 {
        return Err(Hdf5Error::from("H5Tget_size returned zero"));
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    let total = count
        .checked_mul(elem)
        .ok_or("fixed string byte size overflow")?;
    // SAFETY: `collect_manifest` holds the HDF5 lock and `dtype` is a live string type.
    let pad = unsafe { h5t::H5Tget_strpad(dtype.id()) };
    if pad == H5T_str_t::H5T_STR_ERROR {
        return Err(Hdf5Error::from("H5Tget_strpad failed"));
    }
    let mut raw = vec![0u8; total];
    // SAFETY: `collect_manifest` holds the HDF5 lock, `attr` and `dtype` are live, and `raw`
    // holds `total` writable bytes.
    if unsafe { h5a::H5Aread(attr.id(), dtype.id(), raw.as_mut_ptr().cast()) } < 0 {
        return Err(Hdf5Error::from("H5Aread failed"));
    }
    Ok(raw
        .chunks_exact(elem)
        .map(|chunk| {
            let end = if pad == H5T_str_t::H5T_STR_NULLTERM {
                chunk.iter().position(|&b| b == 0).unwrap_or(chunk.len())
            } else if pad == H5T_str_t::H5T_STR_NULLPAD {
                chunk.iter().rposition(|&b| b != 0).map_or(0, |p| p + 1)
            } else if pad == H5T_str_t::H5T_STR_SPACEPAD {
                chunk.iter().rposition(|&b| b != b' ').map_or(0, |p| p + 1)
            } else {
                chunk.len()
            };
            String::from_utf8_lossy(&chunk[..end]).into_owned()
        })
        .collect())
}

fn read_vlen_strings(
    dtype: &Datatype,
    space: &Dataspace,
    count: usize,
    byte_cap: Option<u64>,
    read_fn: impl FnOnce(hid_t, *mut c_void) -> c_int,
) -> Hdf5Result<Option<Vec<String>>> {
    if count == 0 {
        return Ok(Some(Vec::new()));
    }
    // SAFETY: `collect_manifest` holds the HDF5 lock and `dtype` is a live string type.
    let cset = unsafe { h5t::H5Tget_cset(dtype.id()) };
    let desc = if cset == H5T_cset_t::H5T_CSET_ASCII {
        TypeDescriptor::VarLenAscii
    } else if cset == H5T_cset_t::H5T_CSET_UTF8 {
        TypeDescriptor::VarLenUnicode
    } else {
        return Err(Hdf5Error::from("H5Tget_cset failed"));
    };
    let mem_type = Datatype::from_descriptor(&desc)?;
    let mut ptrs: Vec<*mut c_char> = vec![ptr::null_mut(); count];
    if read_fn(mem_type.id(), ptrs.as_mut_ptr().cast()) < 0 {
        return Err(Hdf5Error::from("vlen string read failed"));
    }
    let guard = ReclaimBuffer(&mem_type, space, ptrs);
    let (mut total, mut values) = (0u64, Vec::with_capacity(count));
    for &ptr in &guard.2 {
        let bytes = if ptr.is_null() {
            &[][..]
        } else {
            // SAFETY: Non-null pointers returned by `read_fn` for `H5T_VARIABLE` strings are
            // NUL-terminated C strings valid until `guard` drops.
            unsafe { CStr::from_ptr(ptr) }.to_bytes()
        };
        total = total.saturating_add(bytes.len() as u64);
        if byte_cap.is_some_and(|cap| total > cap) {
            return Ok(None);
        }
        values.push(String::from_utf8_lossy(bytes).into_owned());
    }
    Ok(Some(values))
}

struct ReclaimBuffer<'a, T>(&'a Datatype, &'a Dataspace, Vec<T>);

impl<T> Drop for ReclaimBuffer<'_, T> {
    fn drop(&mut self) {
        if self.2.is_empty() {
            return;
        }
        let (tid, sid, buf) = (
            self.0.id(),
            self.1.id(),
            self.2.as_mut_ptr().cast::<c_void>(),
        );
        sync::sync(|| {
            // SAFETY: `buf` holds variable-length data read with `tid` and `sid`, both of which
            // outlive this buffer, and reclamation runs once.
            let status = unsafe { h5t::H5Treclaim(tid, sid, H5P_DEFAULT, buf) };
            debug_assert!(status >= 0);
        });
    }
}

fn inspect_dataspace(space: &Dataspace) -> Hdf5Result<(Vec<u64>, u64)> {
    match space.extents()? {
        Extents::Null => Ok((Vec::new(), 0)),
        Extents::Scalar => Ok((Vec::new(), 1)),
        Extents::Simple(simple) => {
            let dims = simple
                .dims()
                .into_iter()
                .map(|d| {
                    u64::try_from(d)
                        .map_err(|err| Hdf5Error::from(format!("dataspace dim overflow: {err}")))
                })
                .collect::<Hdf5Result<Vec<u64>>>()?;
            let npoints = dims
                .iter()
                .try_fold(1u64, |acc, &d| acc.checked_mul(d))
                .ok_or("dataspace count overflow")?;
            Ok((dims, npoints))
        }
    }
}

fn classify_datatype(type_id: hid_t) -> Hdf5Result<DatatypeClass> {
    let class = datatype_class(type_id)?;
    Ok(match class {
        H5T_class_t::H5T_INTEGER => DatatypeClass::FixedPoint,
        H5T_class_t::H5T_FLOAT => DatatypeClass::FloatingPoint,
        H5T_class_t::H5T_TIME => DatatypeClass::Time,
        H5T_class_t::H5T_STRING if is_vlen_string_type(type_id)? => DatatypeClass::VlenString,
        H5T_class_t::H5T_STRING => DatatypeClass::String,
        H5T_class_t::H5T_BITFIELD => DatatypeClass::Bitfield,
        H5T_class_t::H5T_OPAQUE => DatatypeClass::Opaque,
        H5T_class_t::H5T_COMPOUND => DatatypeClass::Compound,
        H5T_class_t::H5T_REFERENCE => DatatypeClass::Reference,
        H5T_class_t::H5T_ENUM => DatatypeClass::Enumeration,
        H5T_class_t::H5T_VLEN => DatatypeClass::Vlen,
        H5T_class_t::H5T_ARRAY => DatatypeClass::Array,
        _ if (class as c_int) == H5T_COMPLEX_CLASS => DatatypeClass::Complex,
        _ => DatatypeClass::Unknown,
    })
}

fn contains_variable_length(dtype: &Datatype) -> Hdf5Result<bool> {
    let mut stack = vec![dtype.clone()];
    while let Some(current) = stack.pop() {
        match datatype_class(current.id())? {
            H5T_class_t::H5T_VLEN => return Ok(true),
            H5T_class_t::H5T_STRING if is_vlen_string_type(current.id())? => return Ok(true),
            H5T_class_t::H5T_ARRAY => stack.push(current.base()?),
            H5T_class_t::H5T_COMPOUND => {
                // SAFETY: `collect_manifest` holds the HDF5 lock and `current` is a compound type.
                let count = c_uint::try_from(unsafe { h5t::H5Tget_nmembers(current.id()) })
                    .map_err(|err| Hdf5Error::from(format!("H5Tget_nmembers failed: {err}")))?;
                for index in 0..count {
                    // SAFETY: `collect_manifest` holds the HDF5 lock and `index < count`.
                    let member_id = unsafe { h5t::H5Tget_member_type(current.id(), index) };
                    // SAFETY: `from_id` checks non-negativity and takes ownership of `member_id`.
                    stack.push(unsafe { libhdf5::from_id::<Datatype>(member_id) }?);
                }
            }
            _ => {}
        }
    }
    Ok(false)
}

fn is_vlen_string_type(type_id: hid_t) -> Hdf5Result<bool> {
    if datatype_class(type_id)? != H5T_class_t::H5T_STRING {
        return Ok(false);
    }
    // SAFETY: `collect_manifest` holds the HDF5 lock and `type_id` is a live string datatype.
    let result = unsafe { h5t::H5Tis_variable_str(type_id) };
    (result >= 0)
        .then_some(result > 0)
        .ok_or_else(|| Hdf5Error::from("H5Tis_variable_str failed"))
}

fn datatype_class(type_id: hid_t) -> Hdf5Result<H5T_class_t> {
    // SAFETY: `collect_manifest` holds the HDF5 lock and `type_id` is a live datatype handle.
    let class = unsafe { h5t::H5Tget_class(type_id) };
    (class != H5T_class_t::H5T_NO_CLASS)
        .then_some(class)
        .ok_or_else(|| Hdf5Error::from("H5Tget_class failed"))
}

fn datatype_size(dtype: &Datatype) -> Hdf5Result<u64> {
    let size = dtype.size();
    if size == 0 {
        return Err(Hdf5Error::from("H5Tget_size returned zero"));
    }
    u64::try_from(size).map_err(|err| Hdf5Error::from(format!("datatype size overflow: {err}")))
}
