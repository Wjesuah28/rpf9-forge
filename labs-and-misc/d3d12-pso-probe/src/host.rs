use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;

pub struct Host {
    pub device: ID3D12Device,
}

impl Host {
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        // Keep the original baseline's default adapter selection; verify its identity.
        unsafe {
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device)?;
            let device = device.ok_or("D3D12CreateDevice returned no device")?;
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let adapter = factory.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid())?;
            let desc = adapter.GetDesc1()?;
            if desc.Flags & 2 != 0 || (desc.VendorId == 0x1414 && desc.DeviceId == 0x8c) {
                return Err("software adapter rejected".into());
            }
            if let Ok(vendor) = std::env::var("RPF9_EXPECT_VENDOR") {
                let expected = u32::from_str_radix(vendor.trim_start_matches("0x"), 16)?;
                if desc.VendorId != expected {
                    return Err(format!("unexpected vendor: {:#06x}", desc.VendorId).into());
                }
            }
            eprintln!(
                "ADAPTER_OK vendor={:#06x} device={:#06x} vram_mib={}",
                desc.VendorId,
                desc.DeviceId,
                desc.DedicatedVideoMemory / 1048576
            );
            let mut model = D3D12_FEATURE_DATA_SHADER_MODEL {
                HighestShaderModel: D3D_SHADER_MODEL_6_6,
            };
            device.CheckFeatureSupport(
                D3D12_FEATURE_SHADER_MODEL,
                (&raw mut model).cast(),
                std::mem::size_of_val(&model) as u32,
            )?;
            if model.HighestShaderModel.0 < D3D_SHADER_MODEL_6_6.0 {
                return Err("shader model 6.6 unavailable".into());
            }
            Ok(Self { device })
        }
    }

    pub fn compute_pipeline_with(
        &self,
        root: &ID3D12RootSignature,
        dxil: &[u8],
    ) -> windows::core::Result<ID3D12PipelineState> {
        let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: ManuallyDrop::new(Some(root.clone())),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: dxil.as_ptr().cast(),
                BytecodeLength: dxil.len(),
            },
            ..Default::default()
        };
        // The descriptor owns one explicit reference until the API call returns.
        unsafe {
            let result = self.device.CreateComputePipelineState(&desc);
            ManuallyDrop::drop(&mut desc.pRootSignature);
            result
        }
    }
}
