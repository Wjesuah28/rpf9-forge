mod host;
use host::Host;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let root_bytes = std::fs::read(args.next().ok_or("missing root")?)?;
    let dxil = std::fs::read(args.next().ok_or("missing DXIL")?)?;

    let expected_bytes = std::fs::read(args.next().ok_or("missing CPU reference")?)?;

    assert_eq!(expected_bytes.len(), 256);

    eprintln!("DEVICE_BEGIN");
    let host = Host::new()?;
    eprintln!("DEVICE_OK");

    let dev = &host.device;

    unsafe {
        let root = dev.CreateRootSignature(0, &root_bytes)?;
        eprintln!("ROOT_OK");
        eprintln!("PSO_BEGIN bytes={}", dxil.len());
        let started_pso = Instant::now();
        let pso = host.compute_pipeline_with(&root, &dxil)?;
        println!(
            "TIMING_PSO_MS={:.3}",
            started_pso.elapsed().as_secs_f64() * 1000.0
        );
        eprintln!("PSO_OK");

        let make = |heap, flags, state| -> windows::core::Result<ID3D12Resource> {
            let mut resource = None;
            dev.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: heap,
                    CreationNodeMask: 1,
                    VisibleNodeMask: 1,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: 256,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: flags,
                    ..Default::default()
                },
                state,
                None,
                &mut resource,
            )?;
            Ok(resource.expect("no resource"))
        };

        let gpu = make(
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )?;

        let readback = make(
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;

        let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        })?;

        let alloc: ID3D12CommandAllocator =
            dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;

        let list: ID3D12GraphicsCommandList =
            dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &pso)?;

        list.SetComputeRootSignature(&root);
        list.SetComputeRootUnorderedAccessView(0, gpu.GetGPUVirtualAddress());

        eprintln!("DISPATCH_BEGIN");
        list.Dispatch(1, 1, 1);

        list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(&gpu),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                }),
            },
        }]);

        list.CopyBufferRegion(&readback, 0, &gpu, 0, 256);
        list.Close()?;

        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;

        queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>()?)]);
        queue.Signal(&fence, 1)?;

        let started = Instant::now();

        loop {
            let completed = fence.GetCompletedValue();

            if completed == u64::MAX {
                eprintln!("DEVICE_REMOVED");
                std::process::exit(2);
            }

            if completed >= 1 {
                break;
            }

            if started.elapsed() > Duration::from_secs(15) {
                eprintln!("FENCE_TIMEOUT");
                std::process::exit(3);
            }

            std::thread::sleep(Duration::from_millis(1));
        }

        eprintln!("DISPATCH_OK");

        let mut ptr = std::ptr::null_mut();

        readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 256 }), Some(&mut ptr))?;

        let words = std::slice::from_raw_parts(ptr.cast::<u32>(), 64).to_vec();

        readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));

        eprintln!("READBACK_OK");
        println!("RESULT: {:?}", words);

        for (i, &actual) in words.iter().enumerate() {
            let expected = u32::from_le_bytes(expected_bytes[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!(actual, expected, "element {}", i);
        }

        println!("NUMERIC_VALIDATION_PASS");
    }

    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let kib = std::env::var("RPF9_PSO_STACK_KIB")
        .unwrap_or_else(|_| "4096".into())
        .parse::<usize>()?;
    if !(1024..=16384).contains(&kib) {
        return Err("stack must be in 1024..=16384 KiB".into());
    }
    eprintln!("STACK_REQUEST_KIB={kib}");
    std::thread::Builder::new()
        .name("probe-stack".into())
        .stack_size(kib * 1024)
        .spawn(|| run().map_err(|e| e.to_string()))?
        .join()
        .map_err(|_| "probe thread panicked")??;
    Ok(())
}
