#include "HardwareInfo.h"

#include <QCoreApplication>
#include <QDir>
#include <QFile>
#include <QPointer>
#include <QThreadPool>
#include <QTextStream>

#ifdef Q_OS_WIN
#include <windows.h>
#include <dxgi.h>
#include <d3d12.h>
#endif

namespace {

#ifndef Q_OS_WIN
quint64 meminfoKb(const char* field)
{
    QFile f(QStringLiteral("/proc/meminfo"));
    if (!f.open(QIODevice::ReadOnly | QIODevice::Text))
        return 0;
    const QByteArray want = QByteArray(field) + ':';
    // procfs reports a size of 0, so read it whole instead of testing atEnd()
    for (const QByteArray& line : f.readAll().split('\n')) {
        if (line.startsWith(want)) {
            const QList<QByteArray> parts = line.mid(want.size()).simplified().split(' ');
            return parts.isEmpty() ? 0 : parts.first().toULongLong();
        }
    }
    return 0;
}

QString readTrimmed(const QString& path)
{
    QFile f(path);
    if (!f.open(QIODevice::ReadOnly))
        return {};
    return QString::fromUtf8(f.readAll()).trimmed();
}
#endif

#ifdef Q_OS_WIN
// D3D12_OPTIONS16 of the adapter's device, the way VIctory-SandBar asks it (crates/victory-gpu/src/
// cardpool.rs): Unknown when there is no Direct3D 12 or its runtime does not know the query. The two
// values are from the public DirectX-Headers d3d12.h (MIT), so an older Windows SDK builds this too.
GpuUploadHeaps askUploadHeaps(IDXGIAdapter1* adapter)
{
    constexpr auto kOptions16 = static_cast<D3D12_FEATURE>(45); // D3D12_FEATURE_D3D12_OPTIONS16
    struct Options16 {
        BOOL dynamicDepthBiasSupported;
        BOOL gpuUploadHeapSupported;
    };
    const HMODULE d3d12 = LoadLibraryW(L"d3d12.dll");
    if (!d3d12)
        return GpuUploadHeaps::Unknown;
    GpuUploadHeaps answer = GpuUploadHeaps::Unknown;
    using CreateDevice = HRESULT(WINAPI*)(IUnknown*, D3D_FEATURE_LEVEL, REFIID, void**);
    if (const auto create = reinterpret_cast<CreateDevice>(reinterpret_cast<void*>(GetProcAddress(d3d12, "D3D12CreateDevice")))) {
        ID3D12Device* device = nullptr;
        if (SUCCEEDED(create(adapter, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), reinterpret_cast<void**>(&device))) && device) {
            Options16 options{};
            if (SUCCEEDED(device->CheckFeatureSupport(kOptions16, &options, sizeof(options))))
                answer = options.gpuUploadHeapSupported ? GpuUploadHeaps::Supported : GpuUploadHeaps::Unsupported;
            device->Release();
        }
    }
    FreeLibrary(d3d12);
    return answer;
}
#endif

}

quint64 HardwareInfo::availableRam()
{
#ifdef Q_OS_WIN
    MEMORYSTATUSEX m{};
    m.dwLength = sizeof(m);
    return GlobalMemoryStatusEx(&m) ? m.ullAvailPhys : 0;
#else
    return meminfoKb("MemAvailable") * 1024ULL;
#endif
}

HardwareInfo HardwareInfo::read()
{
    HardwareInfo hw;
#ifdef Q_OS_WIN
    MEMORYSTATUSEX m{};
    m.dwLength = sizeof(m);
    if (GlobalMemoryStatusEx(&m)) {
        hw.totalRamBytes = m.ullTotalPhys;
        hw.availableRamBytes = m.ullAvailPhys;
    }
    IDXGIFactory1* factory = nullptr;
    if (SUCCEEDED(CreateDXGIFactory1(__uuidof(IDXGIFactory1), reinterpret_cast<void**>(&factory))) && factory) {
        IDXGIAdapter1* adapter = nullptr;
        UINT chosen = UINT(-1);
        for (UINT i = 0; factory->EnumAdapters1(i, &adapter) != DXGI_ERROR_NOT_FOUND; ++i) {
            DXGI_ADAPTER_DESC1 desc{};
            const bool ok = SUCCEEDED(adapter->GetDesc1(&desc));
            adapter->Release();
            if (!ok || (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE))
                continue;
            // the adapter with the most dedicated memory: the one "auto" picks on a hybrid laptop
            if (desc.DedicatedVideoMemory > hw.dedicatedVramBytes || hw.gpuName.isEmpty()) {
                hw.gpuName = QString::fromWCharArray(desc.Description).trimmed();
                hw.dedicatedVramBytes = desc.DedicatedVideoMemory;
                hw.gpuVendorId = desc.VendorId;
                chosen = i;
            }
        }
        // only a runner for NVIDIA cards asks (Runners::gpuUploadHeapsProblem), so no other GPU gets a device made on it
        if (hw.gpuVendorId == 0x10DE && chosen != UINT(-1) && SUCCEEDED(factory->EnumAdapters1(chosen, &adapter))) {
            hw.gpuUploadHeaps = askUploadHeaps(adapter);
            adapter->Release();
        }
        factory->Release();
    }
#else
    hw.totalRamBytes = meminfoKb("MemTotal") * 1024ULL;
    hw.availableRamBytes = meminfoKb("MemAvailable") * 1024ULL;
    const QDir drm(QStringLiteral("/sys/class/drm"));
    for (const QString& card : drm.entryList({QStringLiteral("card?")}, QDir::Dirs | QDir::System)) {
        const QString dev = drm.filePath(card + QStringLiteral("/device"));
        const QString vram = readTrimmed(dev + QStringLiteral("/mem_info_vram_total"));
        const QString product = readTrimmed(dev + QStringLiteral("/product_name"));
        const QString vendor = readTrimmed(dev + QStringLiteral("/vendor"));
        const QString device = readTrimmed(dev + QStringLiteral("/device"));
        if (vendor.isEmpty())
            continue;
        if (!product.isEmpty())
            hw.gpuName = product;
        else
            hw.gpuName = QStringLiteral("GPU %1:%2").arg(vendor.mid(2), device.mid(2));
        hw.dedicatedVramBytes = vram.toULongLong();
        hw.gpuVendorId = vendor.toUInt(nullptr, 16);
        break;
    }
#endif
    // XSEMU_GPU="10de:NVIDIA GPU (sample)" stands in for this PC's GPU (screenshot fixtures, tests);
    // a third field in GB says how much VRAM it has ("10de:NVIDIA GeForce GTX 1650:4").
    const QString stand = qEnvironmentVariable("XSEMU_GPU");
    if (!stand.isEmpty()) {
        hw.gpuVendorId = stand.section(QLatin1Char(':'), 0, 0).toUInt(nullptr, 16);
        hw.gpuName = stand.section(QLatin1Char(':'), 1, 1);
        const QString vramGb = stand.section(QLatin1Char(':'), 2);
        if (!vramGb.isEmpty())
            hw.dedicatedVramBytes = vramGb.toULongLong() * 1024ULL * 1024 * 1024;
    }
    const QString heaps = qEnvironmentVariable("XSEMU_GPU_UPLOAD_HEAPS");
    if (!heaps.isEmpty())
        hw.gpuUploadHeaps = heaps == QLatin1String("1") ? GpuUploadHeaps::Supported : GpuUploadHeaps::Unsupported;
    return hw;
}

HardwareMonitor::HardwareMonitor(QObject* parent)
    : QObject(parent)
{
    const QPointer<HardwareMonitor> self = this;
    QThreadPool::globalInstance()->start([self] {
        const HardwareInfo hw = HardwareInfo::read();
        QMetaObject::invokeMethod(qApp, [self, hw] {
            if (!self)
                return;
            self->m_info = hw;
            self->m_ready = true;
            emit self->changed();
        });
    });
}
