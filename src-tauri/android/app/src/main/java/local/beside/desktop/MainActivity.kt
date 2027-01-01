package local.beside.desktop

import android.content.Intent
import android.os.Bundle
import android.view.View
import androidx.activity.enableEdgeToEdge
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
    // Back goes to the previous screen of the app, not out of it.
    override val handleBackNavigation: Boolean = true

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        BesidePlugin.noteIntent(intent)
        // With edge-to-edge the app draws behind the status bar, the navigation bar, a notch and
        // the keyboard. Padding the window by those insets keeps every screen clear of them. This
        // works on old WebViews, where CSS safe-area values do not.
        val root = findViewById<View>(android.R.id.content)
        root.setBackgroundColor(ContextCompat.getColor(this, R.color.beside_ground))
        ViewCompat.setOnApplyWindowInsetsListener(root) { view, insets ->
            val bars = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or
                    WindowInsetsCompat.Type.displayCutout() or
                    WindowInsetsCompat.Type.ime(),
            )
            view.setPadding(bars.left, bars.top, bars.right, bars.bottom)
            WindowInsetsCompat.CONSUMED
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        BesidePlugin.noteIntent(intent)
    }
}
