#include "GameOverrides.h"

#include "AppSettings.h"
#include "GraphicsPreset.h"
#include "Paths.h"
#include "Protocol.h"
#include "Runner.h"
#include "TitleConfig.h"

#include <QJsonObject>

#include <algorithm>
#include <cmath>
#include <optional>

namespace GameOverrides {

namespace {

bool sameValue(const QVariant& a, const QVariant& b)
{
    if (a.typeId() == QMetaType::QString || b.typeId() == QMetaType::QString)
        return a.toString().compare(b.toString(), Qt::CaseInsensitive) == 0;
    if (a.typeId() == QMetaType::Bool || b.typeId() == QMetaType::Bool)
        return a.toBool() == b.toBool();
    return std::abs(a.toDouble() - b.toDouble()) < 1e-6;
}

QString onOff(bool on) { return on ? QStringLiteral("On") : QStringLiteral("Off"); }

QString numberText(double value, bool integer)
{
    return integer ? QString::number(static_cast<qint64>(std::llround(value))) : QString::number(value);
}

// Points current at stored, adding it as a choice of its own when none of the values matches.
void pick(Row& row, const QVariant& stored)
{
    row.current = 0;
    if (!stored.isValid())
        return;
    for (int i = 1; i < row.values.size(); ++i) {
        if (sameValue(stored, row.values[i])) {
            row.current = i;
            return;
        }
    }
    row.labels << (stored.typeId() == QMetaType::Double ? QStringLiteral("%1×").arg(stored.toDouble()) : stored.toString());
    row.values << stored;
    row.current = int(row.values.size()) - 1;
}

Row onOffRow(Kind kind, const QString& key, const QString& label, const QString& help, bool byDefault)
{
    Row row{kind, key, {}, label, help};
    row.labels = {QStringLiteral("Default (%1)").arg(onOff(byDefault)), QStringLiteral("On"), QStringLiteral("Off")};
    row.values = {QVariant(), true, false};
    return row;
}

// A Core setting as a row, or nothing for a type the card has no control for.
std::optional<Row> coreRow(const Protocol::SettingDef& def, const QVariant& stored)
{
    using T = Protocol::SettingType;
    Row row{Kind::Core, def.id, def.group, def.label.isEmpty() ? def.id : def.label, {}};
    row.help = def.help.isEmpty() ? def.id : QStringLiteral("%1 (%2)").arg(def.help, def.id);
    switch (def.type) {
    case T::Bool:
        row.labels = {QStringLiteral("Default (%1)").arg(onOff(def.defaultValue.toBool())), QStringLiteral("On"), QStringLiteral("Off")};
        row.values = {QVariant(), true, false};
        pick(row, stored);
        return row;
    case T::Choice:
        row.labels = {QStringLiteral("Default (%1)").arg(def.defaultValue.toString())};
        row.values = {QVariant()};
        for (const QString& option : def.options) {
            row.labels << option;
            row.values << option;
        }
        pick(row, stored);
        return row;
    case T::Int:
    case T::Float: {
        row.isNumber = true;
        row.integer = def.type == T::Int;
        row.min = def.min.value_or(0);
        row.max = def.max.value_or(row.integer ? 2147483647.0 : 1e9);
        const QString unit = def.unit.isEmpty() ? QString() : QLatin1Char(' ') + def.unit;
        row.numberDefault = QStringLiteral("Default (%1%2)").arg(numberText(def.defaultValue.toDouble(), row.integer), unit);
        if (stored.isValid() && stored.canConvert<double>() && stored.typeId() != QMetaType::QString && stored.typeId() != QMetaType::Bool)
            row.number = stored;
        return row;
    }
    case T::Unknown:
        break;
    }
    return std::nullopt;
}

}

QList<Row> rows(const AppSettings& settings, const QString& titleId, const RunnerSpec* runner)
{
    const QVariantMap chosen = settings.gameOverrides(titleId);
    QList<Row> out;

    const QString deviceDefault = settings.defaultDeviceType();
    Row console{Kind::Console, QStringLiteral("device_type"), {}, QStringLiteral("Console"), QStringLiteral("The console the game is told it runs on")};
    console.labels = {deviceDefault == QLatin1String("anaconda") ? QStringLiteral("Default (X)") : QStringLiteral("Default (S)"), QStringLiteral("Series S"),
                      QStringLiteral("Series X")};
    console.values = {QVariant(), QStringLiteral("lockhart"), QStringLiteral("anaconda")};
    const QVariant device = chosen.value(console.key);
    pick(console, device.isValid() && !sameValue(device, deviceDefault) ? device : QVariant());
    out << console;
    if (!runner)
        return out;

    if (!runner->speaksCoreProtocol()) {
        const QHash<QString, bool> runnerWide = settings.runnerOptions(runner->id);
        for (const RunnerSpec::Option& option : runner->options) {
            Row row = onOffRow(Kind::RunnerOption, AppSettings::gameOptionKey(runner->id, option.key), option.label, option.description,
                               RunnerSpec::optionOn(option, runnerWide));
            row.group = runner->name;
            pick(row, chosen.value(row.key));
            out << row;
        }
        for (const RunnerSpec::Setting& setting : runner->settings) {
            Row row{Kind::RunnerSetting, setting.key, runner->name, setting.label, setting.description, setting.labels};
            for (const QString& value : setting.values)
                row.values << (value.isEmpty() ? QVariant() : QVariant(value));
            const QString value = RunnerSpec::settingValue(setting, chosen);
            row.current = value.isEmpty() ? 0 : int(setting.values.indexOf(value));
            out << row;
        }
        return out;
    }

    if (runner->canOverlay) {
        Row overlay = onOffRow(Kind::Launcher, QStringLiteral("overlay"), QStringLiteral("Overlay at start"),
                               QStringLiteral("Opens the F3 overlay when the game starts"), settings.overlayDefault());
        pick(overlay, chosen.value(overlay.key));
        out << overlay;
    }
    Row preset{Kind::Launcher, QStringLiteral("qualityPreset"), {}, QStringLiteral("Quality preset"), {}, {QStringLiteral("Default (blit)")}, {QVariant()}};
    for (const GraphicsPreset::Preset& p : GraphicsPreset::all()) {
        preset.labels << p.label;
        preset.values << p.key;
    }
    preset.enabled = GraphicsPreset::supported();
    if (preset.enabled)
        pick(preset, chosen.value(preset.key));
    out << preset;

    QJsonArray schema = settings.coreSettingsSchema();
    if (schema.isEmpty())
        schema = fallbackCoreSchema();
    const QVariantMap stored = TitleConfig(Paths::coreSettingsToml(titleId)).values();
    for (const QJsonValue& entry : schema) {
        const Protocol::SettingDef def = Protocol::settingDef(entry.toObject());
        // the console is the row above, and so is the overlay at start where the launcher opens it
        // (it sends the overlay command at connect and keeps the toolbar's state, so the Core's own
        // overlay.open beside it would contradict it); the harness's settings drive its synthetic
        // title, never a game
        if (def.id.isEmpty() || def.id == QLatin1String("console.profile") || def.id.startsWith(QLatin1String("harness."))
            || (runner->canOverlay && def.id == QLatin1String("overlay.open")))
            continue;
        if (std::optional<Row> row = coreRow(def, stored.value(def.id)))
            out << *row;
    }
    return out;
}

bool choose(AppSettings& settings, const QString& titleId, const Row& row, const QVariant& value)
{
    if (row.kind == Kind::Core) {
        TitleConfig file(Paths::coreSettingsToml(titleId));
        if (!value.isValid())
            return file.remove({row.key});
        if (row.isNumber) {
            const double n = std::clamp(value.toDouble(), row.min, row.max);
            return file.set(row.key, row.integer ? QVariant(static_cast<qlonglong>(std::llround(n))) : QVariant(n));
        }
        return file.set(row.key, value);
    }
    if (row.key == QLatin1String("qualityPreset")) {
        // Default puts the standard title budget back when a preset wrote one; a preset drops that
        // reset so its own number applies
        const bool hadPreset = settings.gameOverrides(titleId).contains(row.key);
        if (!value.isValid()) {
            settings.clearGameOverride(titleId, row.key);
            if (hadPreset)
                settings.setGameOverride(titleId, QStringLiteral("title_memory_mb"), 0);
        } else {
            settings.clearGameOverride(titleId, QStringLiteral("title_memory_mb"));
            settings.setGameOverride(titleId, row.key, value);
        }
        return true;
    }
    if (value.isValid())
        settings.setGameOverride(titleId, row.key, value);
    else
        settings.clearGameOverride(titleId, row.key);
    return true;
}

QJsonArray fallbackCoreSchema()
{
    return {QJsonObject{{QStringLiteral("id"), QStringLiteral("gpu.raytracing")},
                        {QStringLiteral("group"), QStringLiteral("GPU")},
                        {QStringLiteral("label"), QStringLiteral("Ray tracing")},
                        {QStringLiteral("help"), QStringLiteral("Off: the title is told there's no ray tracing, builds and ray dispatches are dropped, and traversal finds an empty structure.")},
                        {QStringLiteral("apply"), QStringLiteral("restart")},
                        {QStringLiteral("default"), false},
                        {QStringLiteral("type"), QStringLiteral("bool")}}};
}

}
