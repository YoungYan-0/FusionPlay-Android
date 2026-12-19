package com.airplayreceiver.desktop.backend

import java.nio.file.Files
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class AirPlaySyncSettingsTest {
    @get:Rule val directory = TemporaryFolder()

    @Test
    fun oldSettingsStartAtZeroAndRetainOtherChoicesAcrossCalibrationAndReset() = runBlocking {
        val path = directory.root.toPath().resolve("settings.json")
        val store = SettingsStore(path)
        assertEquals(0, store.load().airPlaySyncOffsetMs)
        Files.write(path, """{"schemaVersion":8,"receiverName":"Tablet","dlnaEnabled":false}""".toByteArray())
        val original = AppSettings(receiverName = "Tablet", dlnaEnabled = false)
        assertEquals(original, store.load())

        for (offset in listOf(-140, 260, 0)) {
            store.update { it.copy(airPlaySyncOffsetMs = offset) }
            val restarted = WindowsStartupManager(SettingsStore(path)).initialize()
            assertEquals(original.copy(airPlaySyncOffsetMs = offset), restarted.settings)
        }
    }

    @Test
    fun clampsOffsetsFromBothDiskAndSettingsChanges() = runBlocking {
        val path = directory.root.toPath().resolve("settings.json")
        val store = SettingsStore(path)
        Files.write(path, """{"airPlaySyncOffsetMs":-5000}""".toByteArray())
        assertEquals(-1_000, store.load().airPlaySyncOffsetMs)
        val updated = store.update { it.copy(airPlaySyncOffsetMs = 5_000) }
        assertEquals(1_000, updated.airPlaySyncOffsetMs)
        assertEquals(1_000, store.load().airPlaySyncOffsetMs)
    }

    @Test
    fun airPlayCoreLogsAreTaggedForServiceExport() {
        val root = directory.root.toPath()
        val logger = FusionPlayDiagnosticLogger(logDirectory = root, processId = 123)
        logger.writeCoreEvent(AppEventParser.parse(
            """{"type":"log","level":"info","message":"AirPlay offset_ms=-140"}""",
        ))
        logger.writeCoreEvent(AppEventParser.parse(
            """{"type":"log","level":"info","message":"Receiver started"}""",
        ))
        val lines = Files.readAllLines(root.resolve(FusionPlayDiagnosticLogger.LOG_FILE_NAME))
            .map { Json.parseToJsonElement(it).jsonObject }
        assertEquals("airplay", lines[0].getValue("component").jsonPrimitive.content)
        assertEquals("AirPlay offset_ms=-140", lines[0].getValue("message").jsonPrimitive.content)
        assertEquals("core", lines[1].getValue("component").jsonPrimitive.content)
    }
}
