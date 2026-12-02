#pragma once

#include <QObject>
#include <QString>

// Whether Direct3D 12 offers GPU upload heaps (D3D12_OPTIONS16's GPUUploadHeapSupported) on the GPU
// below: the Windows 11 24H2 runtime does on a card whose whole memory is visible through resizable BAR.
// Unknown when the runtime did not answer (an older Windows, no Direct3D 12) or nothing asked.
enum class GpuUploadHeaps { Unknown, Supported, Unsupported };

// The real machine: memory and the GPU XSEmu will use. Nothing here is invented: fields the platform
// does not report stay at their "unknown" values (0 / empty).
struct HardwareInfo {
    quint64 totalRamBytes = 0;
    quint64 availableRamBytes = 0;
    QString gpuName;            // empty: unknown
    quint64 dedicatedVramBytes = 0;
    quint32 gpuVendorId = 0;    // PCI vendor of that GPU (DXGI VendorId, /sys .../vendor); 0: unknown
    // asked of an NVIDIA GPU only; %XSEMU_GPU_UPLOAD_HEAPS% (1 or 0) stands in for the answer
    GpuUploadHeaps gpuUploadHeaps = GpuUploadHeaps::Unknown;

    static HardwareInfo read();
    static quint64 availableRam(); // cheap, for polling

    QString gpuNameOrUnknown() const { return gpuName.isEmpty() ? QStringLiteral("Unknown GPU") : gpuName; }
};

// HardwareInfo::read() once, on a worker thread when the launcher starts; DXGI adapter enumeration
// can take a noticeable moment. Until it lands info() holds the unknown values.
class HardwareMonitor : public QObject {
    Q_OBJECT
public:
    explicit HardwareMonitor(QObject* parent = nullptr);
    bool ready() const { return m_ready; }
    const HardwareInfo& info() const { return m_info; }
    QString gpuLabel() const { return m_ready ? m_info.gpuNameOrUnknown() : QStringLiteral("Detecting..."); }

signals:
    void changed();

private:
    HardwareInfo m_info;
    bool m_ready = false;
};
