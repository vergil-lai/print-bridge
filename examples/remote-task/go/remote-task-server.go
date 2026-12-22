package main

import (
	"encoding/json"
	"log"
	"net/http"
	"os"
)

const (
	token    = "dev-token"
	pdfURL   = "https://raw.githubusercontent.com/vergil-lai/print-bridge-jssdk/main/examples/assets/printbridge-a4-sample.pdf"
	imageURL = "https://raw.githubusercontent.com/vergil-lai/print-bridge-jssdk/main/examples/assets/printbridge-a4-sample.jpg"
)

type printBatchTask struct {
	Type      string     `json:"type"`
	RequestID string     `json:"request_id"`
	BatchID   string     `json:"batch_id"`
	Jobs      []printJob `json:"jobs"`
}

type printJob struct {
	JobID   string `json:"job_id"`
	Format  string `json:"format"`
	FileURL string `json:"file_url"`
	Copies  int    `json:"copies"`
}

func main() {
	server := &remoteTaskServer{}

	http.HandleFunc("/print-task", server.handlePrintTask)

	http.HandleFunc("/heartbeat", server.handlePrintTask)
	port := os.Getenv("PORT")
	if port == "" {
		port = "18080"
	}
	address := "127.0.0.1:" + port
	log.Printf("Remote task example listening on http://%s/print-task", address)
	log.Fatal(http.ListenAndServe(address, nil))
}

type remoteTaskServer struct{}

func (server *remoteTaskServer) handlePrintTask(writer http.ResponseWriter, request *http.Request) {
	expected := token
	if request.URL.Path == "/heartbeat" {
		expected = "monitor-token"
	}
	if request.Header.Get("Authorization") != "Bearer "+expected {
		writeJSON(writer, http.StatusUnauthorized, map[string]string{"error": "unauthorized"})
		return
	}

	if request.URL.Path == "/heartbeat" && request.Method != http.MethodPost {
		writer.WriteHeader(http.StatusMethodNotAllowed)
		return
	}
	if request.Method != http.MethodPost && request.Header.Get("X-PrintBridge-Test") == "true" {
		handleConnectionTest(writer, request)
		return
	}

	switch request.Method {
	case http.MethodGet:
		server.handleFetchTask(writer)
	case http.MethodPost:
		server.handleStatusReport(writer, request)
	default:
		writeJSON(writer, http.StatusMethodNotAllowed, map[string]string{"error": "method_not_allowed"})
	}
}

func (server *remoteTaskServer) handleFetchTask(writer http.ResponseWriter) {
	writeJSON(writer, http.StatusOK, printBatchTask{
		Type:      "print_batch",
		RequestID: "REQ-GO-BATCH",
		BatchID:   "BATCH-GO-SAMPLE",
		Jobs: []printJob{
			{
				JobID:   "JOB-GO-PDF",
				Format:  "pdf",
				FileURL: pdfURL,
				Copies:  1,
			},
			{
				JobID:   "JOB-GO-IMAGE",
				Format:  "image",
				FileURL: imageURL,
				Copies:  1,
			},
		},
	})
}

func (server *remoteTaskServer) handleStatusReport(writer http.ResponseWriter, request *http.Request) {
	var report map[string]any
	if err := json.NewDecoder(request.Body).Decode(&report); err != nil {
		writeJSON(writer, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}

	test := request.Header.Get("X-PrintBridge-Test") == "true"
	if request.URL.Path == "/heartbeat" || report["event"] == "heartbeat" {
		id := os.Getenv("DEVICE_ID")
		if id == "" {
			id = "warehouse-01"
		}
		seq, ok := report["seq"].(float64)
		event, _ := report["event_id"].(string)
		session, _ := report["session_id"].(string)
		if report["event"] != "heartbeat" || report["schema_version"] != float64(1) || report["device_id"] != id || request.Header.Get("X-PrintBridge-Device-Id") != id || event == "" || session == "" || !ok || seq != float64(int64(seq)) || seq < 0 || (!test && seq == 0) {
			writer.WriteHeader(http.StatusBadRequest)
			return
		}
		// Only production events belong in storage. See the PHP transaction example.
		if !test {
			log.Printf("heartbeat received for %s", id)
		}
		writer.WriteHeader(http.StatusNoContent)
		return
	}
	if test {
		writer.WriteHeader(http.StatusNoContent)
		return
	}
	if report["event"] == "job_status" {
		log.Printf("attempt=%v event=%v seq=%v status=%v", report["attempt_id"], report["event_id"], report["seq"], report["status"])
	} else {
		log.Printf("job=%v status=%v", report["job_id"], report["status"])
	}
	writer.WriteHeader(http.StatusNoContent)
}

func handleConnectionTest(writer http.ResponseWriter, request *http.Request) {
	switch request.Method {
	case http.MethodGet, http.MethodPost:
		writer.WriteHeader(http.StatusNoContent)
	default:
		writeJSON(writer, http.StatusMethodNotAllowed, map[string]string{"error": "method_not_allowed"})
	}
}

func writeJSON(writer http.ResponseWriter, statusCode int, body any) {
	writer.Header().Set("Content-Type", "application/json; charset=utf-8")
	writer.WriteHeader(statusCode)
	if err := json.NewEncoder(writer).Encode(body); err != nil {
		log.Printf("failed to write JSON response: %v", err)
	}
}
