package app.beacon.desktop

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat

/**
 * Runs while you're in a call, and shows a notification that says so.
 *
 * Android stops apps that aren't on the screen, and takes the microphone
 * from them, unless they run a service like this. The call itself is in the
 * Rust code; this only keeps it alive.
 */
class CallService : Service() {
  private var awake: PowerManager.WakeLock? = null

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    ServiceCompat.startForeground(this, NOTIFICATION, notification(), serviceType())
    if (awake == null) {
      // Released in onDestroy, when the call ends.
      awake = getSystemService(PowerManager::class.java)
        .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "beacon:call")
        .apply { acquire() }
    }
    // Without the app there is no call to come back to.
    return START_NOT_STICKY
  }

  override fun onDestroy() {
    awake?.release()
    awake = null
    super.onDestroy()
  }

  /** The microphone, or only sound for someone who didn't allow it. */
  private fun serviceType(): Int {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return 0
    val mic = ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO)
    return if (mic == PackageManager.PERMISSION_GRANTED) {
      ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE or
        ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
    } else {
      ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
    }
  }

  private fun notification(): Notification {
    getSystemService(NotificationManager::class.java).createNotificationChannel(
      NotificationChannel(CHANNEL, getString(R.string.call_channel), NotificationManager.IMPORTANCE_LOW)
    )
    val open = PendingIntent.getActivity(
      this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE
    )
    return NotificationCompat.Builder(this, CHANNEL)
      .setSmallIcon(R.drawable.ic_call)
      .setContentTitle(getString(R.string.call_title))
      .setContentText(getString(R.string.call_text))
      .setContentIntent(open)
      .setCategory(NotificationCompat.CATEGORY_CALL)
      .setOngoing(true)
      .build()
  }

  companion object {
    private const val CHANNEL = "call"
    private const val NOTIFICATION = 1_000_001

    fun start(context: Context) {
      ContextCompat.startForegroundService(context, Intent(context, CallService::class.java))
    }

    fun stop(context: Context) {
      context.stopService(Intent(context, CallService::class.java))
    }
  }
}
