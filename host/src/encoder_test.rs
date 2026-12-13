//! Isolated offline GPU fixtures; never capture a desktop or open a session.
use windows::Win32::{
    Foundation::HMODULE,
    Graphics::{Direct3D::D3D_DRIVER_TYPE_WARP, Direct3D11::*, Dxgi::Common::*},
};
pub(crate) fn texture() -> (ID3D11Device, ID3D11Texture2D) {
    unsafe {
        let mut device = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .unwrap();
        let device = device.unwrap();
        let mut texture = None;
        device
            .CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: 1920,
                    Height: 1088,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    ..Default::default()
                },
                None,
                Some(&mut texture),
            )
            .unwrap();
        (device, texture.unwrap())
    }
}
