#![no_std]
#[repr(C,packed)]
pub struct Word<T>(u8, T);
macro_rules! subject {
    ($store:ident,$multi:ident,$ty:ty) => {
        #[no_mangle] pub unsafe extern "C" fn $store(p:*mut Word<$ty>, v:i64) {
            (*p).1 = v as $ty;
        }
        #[no_mangle] pub unsafe extern "C" fn $multi(p:*mut Word<$ty>, v:i64, seed:i64)->i64 {
            let narrow=v as $ty;
            (*p).1=narrow;
            (narrow as i64).wrapping_add(seed)
        }
    }
}
subject!(s8,m8,i8);
subject!(s16,m16,i16);
subject!(s32,m32,i32);
subject!(u8s,u8m,u8);
subject!(u16s,u16m,u16);
subject!(u32s,u32m,u32);

#[no_mangle]
pub unsafe extern "C" fn signed_byte(p: *const Word<u8>) -> bool {
    ((*p).1 as i8) >= -64
}

#[no_mangle]
pub unsafe extern "C" fn unsigned_word(p: *const Word<i16>) -> bool {
    ((*p).1 as u16) < 0xc001
}

#[no_mangle]
pub unsafe extern "C" fn signed_word(p: *const Word<u16>) -> bool {
    ((*p).1 as i16) <= -129
}
