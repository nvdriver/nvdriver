// R4: literal errno returns from nv_rs_* exports.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_demo_bad(x: i32) -> i32 {
    if x == 0 {
        return -22; // expect R4
    }
    match x {
        1 => -16, // expect R4
        _ => {}
    }
    let s = "return -5";
    let _c = '"';
    if x > 3 {
        -28 // expect R4
    } else {
        x - 1
    }
}

#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn nv_rs_demo_good<'a>(x: &'a i32) -> i32 {
    if *x == 0 {
        return ffi_status(-22);
    }
    *x - 1
}

#[no_mangle]
pub extern "C" fn nv_rs_demo_void(x: i32) {
    let _ = -22;
}

#[no_mangle]
pub extern "C" fn nv_rs_demo_lifetime_bad<'a>(x: &'a i32) -> i32 {
    if *x == 0 {
        return -22; // expect R4
    }
    if *x == 1 {
        return -5; // TODO: ffi_status( expect R4
    }
    ffi_status(
        -16,
    )
}

#[no_mangle]
pub extern "C" fn nv_rs_demo_wrapped(x: i32) -> i32 {
    if x == 0 {
        return ffi_status({ -22 });
    }
    ffi_status(match x {
        1 => {
            0
        }
        _ => -22,
    })
}

#[no_mangle]
pub extern "C" fn nv_rs_demo_wrapped_return(x: i32) -> i32 {
    ffi_status({
        if x == 0 {
            return -22; // expect R4
        }
        0
    })
}

fn helper() -> i32 {
    -12
}
