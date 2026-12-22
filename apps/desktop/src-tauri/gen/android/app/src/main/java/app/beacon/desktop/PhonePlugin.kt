package app.beacon.desktop

import android.Manifest
import android.app.Activity
import android.content.ContentValues
import android.content.Intent
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.provider.Settings
import app.tauri.PermissionState
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File
import java.io.IOException

private const val MICROPHONE = "microphone"

@InvokeArg
class SaveArgs {
  lateinit var name: String
  lateinit var text: String
}

/** What Beacon's Rust code (`shell/phone.rs`) asks Android for. */
@TauriPlugin(
  permissions = [Permission(strings = [Manifest.permission.RECORD_AUDIO], alias = MICROPHONE)]
)
class PhonePlugin(private val activity: Activity) : Plugin(activity) {

  /** Answers once it was allowed or refused, now or earlier. */
  @Command
  fun askForMicrophone(invoke: Invoke) {
    if (getPermissionState(MICROPHONE) == PermissionState.GRANTED) invoke.resolve()
    else requestPermissionForAlias(MICROPHONE, invoke, "microphoneAnswered")
  }

  @PermissionCallback
  fun microphoneAnswered(invoke: Invoke) {
    invoke.resolve()
  }

  @Command
  fun startCall(invoke: Invoke) {
    CallService.start(activity)
    invoke.resolve()
  }

  @Command
  fun endCall(invoke: Invoke) {
    CallService.stop(activity)
    invoke.resolve()
  }

  /** The name set in the phone's settings, or its model. */
  @Command
  fun deviceName(invoke: Invoke) {
    val name = Settings.Global.getString(activity.contentResolver, Settings.Global.DEVICE_NAME)
    invoke.resolve(text(if (name.isNullOrBlank()) Build.MODEL else name))
  }

  @Command
  fun saveDownload(invoke: Invoke) {
    val args = invoke.parseArgs(SaveArgs::class.java)
    try {
      invoke.resolve(text(save(args.name, args.text)))
    } catch (e: IOException) {
      invoke.reject("Couldn't save the file: ${e.message}")
    }
  }

  private fun save(name: String, text: String): String {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
      // Older versions want a permission for the shared folder.
      val dir = activity.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)
      val file = File(dir, name)
      file.writeText(text)
      return file.path
    }
    val about = ContentValues().apply {
      put(MediaStore.Downloads.DISPLAY_NAME, name)
      put(MediaStore.Downloads.MIME_TYPE, "text/plain")
    }
    val files = activity.contentResolver
    val uri = files.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, about)
      ?: throw IOException("no Downloads folder")
    val out = files.openOutputStream(uri) ?: throw IOException("can't write there")
    out.use { it.write(text.toByteArray()) }
    return "${Environment.DIRECTORY_DOWNLOADS}/$name"
  }

  /** Opens Beacon again in a new process and ends this one. */
  @Command
  fun restart(invoke: Invoke) {
    val launch = activity.packageManager.getLaunchIntentForPackage(activity.packageName)
    CallService.stop(activity)
    activity.startActivity(Intent.makeRestartActivityTask(launch?.component))
    Runtime.getRuntime().exit(0)
  }

  private fun text(value: String) = JSObject().apply { put("value", value) }
}
