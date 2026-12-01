use super::{ALPHA_MIN, Field, Point, decay, field_seed, prepare};
use std::ffi::{CStr, OsStr, c_char, c_int};
use std::io;
use std::time::Instant;

#[repr(C)]
struct Link {
    target: u32,
    bias: f32,
    strength: f32,
    rest: f32,
}

#[repr(C)]
struct Tick {
    gravity: f32,
    repulsion: f32,
    spring: f32,
}

const _: () = assert!(
    std::mem::size_of::<Point>() == 8
        && std::mem::size_of::<Link>() == 16
        && std::mem::size_of::<Tick>() == 12
);

unsafe extern "C" {
    fn cosmos_metal_layout(
        shader: *const u8,
        shader_len: usize,
        points: *mut Point,
        node_count: u32,
        mass_order: *const u32,
        jitter: *const Point,
        offsets: *const u32,
        links: *const Link,
        link_count: u32,
        ticks: *const Tick,
        tick_count: usize,
        profile: c_int,
        error: *mut c_char,
        error_size: usize,
    ) -> c_int;
}

pub(super) fn layout_metal(field: &Field) -> Result<Vec<Point>, Box<dyn std::error::Error>> {
    let profile = std::env::var_os("BUILD_GRAPH_METAL_PROFILE").as_deref() == Some(OsStr::new("1"));
    let started = profile.then(Instant::now);
    let prepared = prepare(field, field_seed(field));
    let packing = started.map(|started| {
        let now = Instant::now();
        eprintln!(
            "metal prepare {:.3} ms",
            (now - started).as_secs_f64() * 1000.0
        );
        now
    });
    let mut points = prepared.points;
    let n = u32::try_from(points.len())?;
    // The driver uses as many as four sparse entries for each input record.
    if n > u32::MAX / (12 * 4) {
        return Err("the Field exceeds the Metal solver's index capacity".into());
    }
    let order: Vec<_> = prepared.mass_order.iter().map(|&i| i as u32).collect();

    let mut offsets = Vec::with_capacity(2 * (points.len() + 1));
    let mut links = Vec::new();
    for pass in prepared.links {
        for row in pass {
            offsets.push(u32::try_from(links.len())?);
            links.extend(row.into_iter().map(|link| Link {
                target: link.target as u32,
                bias: link.bias,
                strength: link.strength,
                rest: link.rest,
            }));
        }
        offsets.push(u32::try_from(links.len())?);
    }

    let mut alpha = 1.0;
    let mut ticks = Vec::with_capacity(1001);
    let decay = decay();
    while alpha >= ALPHA_MIN {
        let a = alpha as f32;
        ticks.push(Tick {
            gravity: 0.6 * a * 0.1,
            repulsion: a * prepared.repulsion,
            spring: 1.7 * a,
        });
        alpha += -alpha * decay;
    }

    if let Some(packing) = packing {
        eprintln!(
            "metal pack_inputs {:.3} ms",
            packing.elapsed().as_secs_f64() * 1000.0
        );
    }
    let shader = concat!(
        include_str!("metal_bindings.h"),
        "\n",
        include_str!("cosmos.metal")
    );
    let mut error = [0 as c_char; 1024];
    // These contiguous arrays remain borrowed until the driver completes all
    // commands, copies the settled points back, and returns.
    let status = unsafe {
        cosmos_metal_layout(
            shader.as_ptr(),
            shader.len(),
            points.as_mut_ptr(),
            n,
            order.as_ptr(),
            prepared.jitter.as_ptr(),
            offsets.as_ptr(),
            links.as_ptr(),
            u32::try_from(links.len())?,
            ticks.as_ptr(),
            ticks.len(),
            c_int::from(profile),
            error.as_mut_ptr(),
            error.len(),
        )
    };
    if status != 0 {
        // The buffer starts zeroed, and the driver uses snprintf.
        let description = unsafe { CStr::from_ptr(error.as_ptr()) };
        return Err(io::Error::other(description.to_string_lossy().into_owned()).into());
    }
    Ok(points)
}
