package main

import (
	"encoding/json"
	"fmt"
	"log"
	"net"
	"net/http"
	"os"
	"runtime"
	"sync"
	"time"
)

func memory() {
	channels := make([]chan int, 100000)
	var ready sync.WaitGroup
	ready.Add(len(channels))
	for index := range channels {
		channels[index] = make(chan int)
		go func(inbox chan int) {
			count := 0
			ready.Done()
			for delta := range inbox {
				count += delta
				inbox <- count
			}
		}(channels[index])
	}
	ready.Wait()
	fmt.Println(len(channels))
	time.Sleep(10 * time.Second)
	runtime.KeepAlive(channels)
}

func main() {
	if os.Args[1] == "memory" {
		memory()
		return
	}
	var lock sync.Mutex
	count := 0
	http.HandleFunc("POST /inc", func(response http.ResponseWriter, request *http.Request) {
		var args [1]int
		if err := json.NewDecoder(request.Body).Decode(&args); err != nil {
			response.WriteHeader(http.StatusBadRequest)
			return
		}
		lock.Lock()
		count += args[0]
		reply := count
		lock.Unlock()
		response.Header().Set("Content-Type", "application/json")
		json.NewEncoder(response).Encode(struct {
			Reply int `json:"reply"`
		}{reply})
	})
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		log.Fatal(err)
	}
	fmt.Printf("{\"listening\":\"http://%s\"}\n", listener.Addr())
	log.Fatal(http.Serve(listener, nil))
}
