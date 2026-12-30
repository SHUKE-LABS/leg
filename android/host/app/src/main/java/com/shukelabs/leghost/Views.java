package com.shukelabs.leghost;

import android.app.Activity;
import android.view.View;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

/** The plain column of texts and buttons both screens are made of. */
final class Views {
    private final Activity activity;
    private final LinearLayout column;

    Views(Activity activity) {
        this.activity = activity;
        int gap = pixels(24);
        column = new LinearLayout(activity);
        column.setOrientation(LinearLayout.VERTICAL);
        column.setPadding(gap, gap, gap, gap);
        ScrollView scroll = new ScrollView(activity);
        // The system bars lie over the window from API 35 on.
        scroll.setFitsSystemWindows(true);
        scroll.addView(column);
        activity.setContentView(scroll);
    }

    private int pixels(int dp) {
        return Math.round(dp * activity.getResources().getDisplayMetrics().density);
    }

    void clear() {
        column.removeAllViews();
    }

    <V extends View> V add(V view) {
        LinearLayout.LayoutParams layout = new LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT);
        layout.bottomMargin = pixels(12);
        column.addView(view, layout);
        return view;
    }

    TextView title(CharSequence text) {
        TextView view = text(text);
        view.setTextAppearance(android.R.style.TextAppearance_DeviceDefault_Large);
        view.setAccessibilityHeading(true);
        return view;
    }

    TextView text(CharSequence text) {
        TextView view = add(new TextView(activity));
        view.setTextAppearance(android.R.style.TextAppearance_DeviceDefault_Medium);
        view.setText(text);
        return view;
    }

    Button button(int text, Runnable action) {
        Button button = add(new Button(activity));
        button.setText(text);
        // A window of another app over this one must not lead the user to press a button.
        button.setFilterTouchesWhenObscured(true);
        button.setOnClickListener(view -> action.run());
        return button;
    }
}
